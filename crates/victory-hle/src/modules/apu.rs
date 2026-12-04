//! The console's audio decoder (`xapu.dll`): Opus packets in, float PCM out.
//!
//! A title connects once for one kind of processing, gets a block of memory
//! for its packets and output, and then queues per-stream commands
//! (activate, process, reset, deactivate) and dequeues one result per
//! command. We decode each command when it is queued, so its result is ready
//! at once; the order of results is the order of commands.
//!
//! With `VICTORY_APU_DECODE_THREAD=1` (off by default) a thread of ours per
//! connection decodes instead, in the order the commands were queued, and
//! the title's calls see what they saw before: the same return codes and
//! counts at the call, the event set at the call that queues a signalling
//! command, the same results in the same order, the same samples. Only
//! when a result is wanted (`XApuDequeueResult`) before the thread has made
//! it does the title wait there for it. What changes is when the output
//! bytes are written: after the call that queues the command, before its
//! result is dequeued, where they were written inside that call. (Another
//! port, staticman256 41702044, measured the decode at the call as 26 % of
//! the busiest title thread's samples driving through a busy scene; it also
//! lets the title poll `PENDING_RESULTS` as on the console, which changes
//! what the title sees, so that part is not taken.)
#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::alloc::Layout;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use opus_pure::OpusDecoder;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentThread, GetThreadPriority, SetEvent, SetThreadPriority,
};

use super::xasync::E_INVALIDARG;
use super::xgameruntime::{HRESULT, S_OK};
use crate::{HleModule, hle_export};

const E_NOTIMPL: HRESULT = 0x8000_4001_u32 as i32;
const E_OUTOFMEMORY: HRESULT = 0x8007_000E_u32 as i32;
const QUEUE_FULL: HRESULT = 0x8AC8_1000_u32 as i32;
/// No result yet, which titles poll for.
pub(crate) const PENDING_RESULTS: HRESULT = 0x8AC8_1001_u32 as i32;
const INVALID_COMMAND: HRESULT = 0x8AC8_1002_u32 as i32;
const INVALID_STREAM: HRESULT = 0x8AC8_1003_u32 as i32;
const ALREADY_ACTIVE: HRESULT = 0x8AC8_1005_u32 as i32;
const BAD_PACKET: HRESULT = 0x8AC8_1008_u32 as i32;

/// Processing kinds; only plain decoding is implemented.
const DECODE_OPUS: u32 = 1;

const ACTIVATE: u32 = 1;
const DEACTIVATE: u32 = 2;
const PROCESS: u32 = 3;
const NOTIFY: u32 = 4;
const RESET: u32 = 5;

/// Command option: signal the connection's event when the result is ready.
const SIGNAL: u32 = 1;
/// Connect options.
const DEINTERLEAVED_OUTPUT: u32 = 4;
const RESULT_EVENT: u32 = 8;

/// The longest Opus packet duration at 48 kHz (120 ms).
const MAX_FRAMES: usize = 5760;

#[repr(C)]
pub struct ConnectInput {
    process: u32,
    streams: u32,
    commands_per_stream: u32,
    memory: u32,
    frames_per_output: u32,
    options: u32,
}

#[repr(C)]
pub struct ConnectOutput {
    memory: *mut c_void,
    result_event: HANDLE,
}

/// What every command starts with, and what its result echoes.
#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct CommandId {
    kind: u32,
    stream: u32,
    sequence: u32,
    options: u32,
    context: u64,
}

#[repr(C, packed)]
struct Activate {
    id: CommandId,
    channels: u32,
    init_length: u32,
    init: *const c_void,
    start_pitch: f32,
    processing_length: u32,
    processing: *mut c_void,
}

#[repr(C, packed)]
#[derive(Clone, Copy)]
struct Process {
    id: CommandId,
    pitch_ramp: f32,
    target_pitch: f32,
    first_frame: u32,
    frame_count: u32,
    input_length: u32,
    input: *const u8,
    output_length: u32,
    output: *mut u8,
}

#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct ApuResult {
    id: CommandId,
    state: u32,
    state_data: u64,
    usec: u64,
    error: HRESULT,
    frames: u32,
    output_length: u32,
    output: *mut u8,
    pitch: f32,
    input_length: u32,
    input: *const u8,
}

// SAFETY: the raw pointers are title addresses carried through, never
// dereferenced after the result is made.
unsafe impl Send for ApuResult {}

pub struct Connection {
    memory: *mut u8,
    layout: Layout,
    event: HANDLE,
    options: u32,
    per_stream: u32,
    shared: Arc<Shared>,
    /// The decoding thread ([`decode_thread`]); `None`: decoded at the call.
    worker: Option<JoinHandle<()>>,
}

/// What the title's calls and the decoding thread share.
struct Shared {
    state: Mutex<State>,
    /// Told when a command is queued for the thread, or the connection goes.
    queued: Condvar,
    /// Told when the thread has made a result.
    made: Condvar,
}

struct State {
    /// The decoders, when decoded at the call (the thread keeps its own).
    streams: Vec<Option<OpusDecoder>>,
    /// Results not yet dequeued (made or not), per stream.
    queued: Vec<u32>,
    /// Results made, oldest first.
    results: VecDeque<ApuResult>,
    /// Commands queued for the thread and not yet run, oldest first. Every
    /// result made comes before all of these, so the oldest result not
    /// dequeued is the front of `results` whenever that is not empty.
    waiting: VecDeque<Command>,
    /// The thread runs one (taken out of `waiting`, not in `results` yet).
    running: bool,
    /// The connection goes: the thread stops once `waiting` is empty.
    closing: bool,
    commands: u32,
    dequeued: u32,
}

impl State {
    /// Results the title has not dequeued that are not made yet.
    fn unmade(&self) -> usize {
        self.waiting.len() + usize::from(self.running)
    }
}

/// A command as the title queued it, read out of its memory at the call.
enum Command {
    Activate(CommandId, u32),
    Deactivate(CommandId),
    Reset(CommandId),
    Notify(CommandId),
    /// With the packet copied at the call when the thread decodes it later
    /// (the title may write the next packet there once the call returned,
    /// as it could when we decoded inside the call); `None`: read at the
    /// command's own pointer.
    Process(Process, Option<Box<[u8]>>),
}

// SAFETY: the raw pointers are title addresses (the output buffer) that the
// title keeps for the command until its result is dequeued, as on the
// console; the dequeue waits for the result.
unsafe impl Send for Command {}

fn lock(s: &Shared) -> std::sync::MutexGuard<'_, State> {
    s.state.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether a thread of ours decodes (`VICTORY_APU_DECODE_THREAD=1`; off by
/// default: decoded inside `XApuEnqueueCommand`, as before).
fn decode_thread() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_APU_DECODE_THREAD").is_some_and(|v| v == "1"))
}

/// The decoding threads' counts since the last line ([`Meter::line`]).
struct Meter {
    commands: AtomicU64,
    decode_ns: AtomicU64,
    /// The title's waits for a result in `XApuDequeueResult`: all, longest.
    wait_ns: AtomicU64,
    wait_most_ns: AtomicU64,
    /// Results not made yet behind a command just queued, at most.
    depth_most: AtomicU64,
    /// When the last line was written (ms since the first look).
    last_ms: AtomicU64,
}

static METER: Meter = Meter {
    commands: AtomicU64::new(0),
    decode_ns: AtomicU64::new(0),
    wait_ns: AtomicU64::new(0),
    wait_most_ns: AtomicU64::new(0),
    depth_most: AtomicU64::new(0),
    last_ms: AtomicU64::new(0),
};

impl Meter {
    fn waited(&self, took: Duration) {
        let ns = took.as_nanos() as u64;
        self.wait_ns.fetch_add(ns, Relaxed);
        self.wait_most_ns.fetch_max(ns, Relaxed);
    }

    fn depth(&self, unmade: usize) {
        self.depth_most.fetch_max(unmade as u64, Relaxed);
    }

    /// One command run on the thread in `took`; every five seconds a line.
    fn ran(&self, took: Duration) {
        self.commands.fetch_add(1, Relaxed);
        self.decode_ns.fetch_add(took.as_nanos() as u64, Relaxed);
        static EPOCH: OnceLock<Instant> = OnceLock::new();
        let now = EPOCH.get_or_init(Instant::now).elapsed().as_millis() as u64;
        let last = self.last_ms.load(Relaxed);
        if now.saturating_sub(last) < 5000 || self.last_ms.compare_exchange(last, now, Relaxed, Relaxed).is_err() {
            return;
        }
        let seconds = now.saturating_sub(last).max(1) as f64 / 1000.0;
        let commands = self.commands.swap(0, Relaxed);
        let decode = self.decode_ns.swap(0, Relaxed) as f64 / 1e6;
        let wait = self.wait_ns.swap(0, Relaxed) as f64 / 1e6;
        let most = self.wait_most_ns.swap(0, Relaxed) as f64 / 1e6;
        let depth = self.depth_most.swap(0, Relaxed);
        tracing::info!(
            "audio decode thread: {:.0} commands a second, {:.2} ms decoding a second, the title waited {:.2} ms a second for results (longest {most:.2} ms), queue depth most {depth}",
            commands as f64 / seconds,
            decode / seconds,
            wait / seconds,
        );
    }
}

pub extern "system" fn XApuConnect(
    input: *const ConnectInput,
    output: *mut ConnectOutput,
    handle: *mut *mut Connection,
) -> HRESULT {
    connect(input, output, handle, decode_thread())
}

/// [`XApuConnect`]; `threaded`: a thread of ours decodes ([`decode_thread`]).
fn connect(
    input: *const ConnectInput,
    output: *mut ConnectOutput,
    handle: *mut *mut Connection,
    threaded: bool,
) -> HRESULT {
    if input.is_null() || output.is_null() || handle.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked non-null.
    let input = unsafe { &*input };
    if !(1..=500).contains(&input.streams)
        || !(1..=16).contains(&input.commands_per_stream)
        || input.memory == 0
    {
        return E_INVALIDARG;
    }
    if input.process != DECODE_OPUS {
        // shortcut: rate conversion (decode-convert, PCM convert) is not
        // implemented; add a resampler if a title connects for it.
        tracing::warn!(
            process = input.process,
            "audio decoder: processing kind not implemented"
        );
        return E_NOTIMPL;
    }
    if input.frames_per_output != 0 {
        return E_INVALIDARG;
    }
    let Ok(layout) = Layout::from_size_align(input.memory as usize, 16) else {
        return E_INVALIDARG;
    };
    // SAFETY: non-zero size.
    let memory = unsafe { std::alloc::alloc_zeroed(layout) };
    if memory.is_null() {
        return E_OUTOFMEMORY;
    }
    let event = if input.options & RESULT_EVENT != 0 {
        // SAFETY: plain auto-reset event, no name.
        let event = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
        if event.is_null() {
            // SAFETY: allocated above with `layout`.
            unsafe { std::alloc::dealloc(memory, layout) };
            return E_OUTOFMEMORY;
        }
        event
    } else {
        std::ptr::null_mut()
    };
    let streams = input.streams as usize;
    tracing::info!(
        streams,
        memory = input.memory,
        options = input.options,
        "audio decoder connected"
    );
    let shared = Arc::new(Shared {
        state: Mutex::new(State {
            streams: if threaded { Vec::new() } else { (0..streams).map(|_| None).collect() },
            queued: vec![0; streams],
            results: VecDeque::new(),
            waiting: VecDeque::new(),
            running: false,
            closing: false,
            commands: 0,
            dequeued: 0,
        }),
        queued: Condvar::new(),
        made: Condvar::new(),
    });
    // The thread runs at the priority of the thread that connects (the
    // title's sound thread, or one beside it): the title waits for it when
    // it wants a result it has not made yet. If it cannot be made, decoded
    // at the call as before.
    let worker = if threaded {
        // SAFETY: plain queries of the calling thread.
        let priority = unsafe { GetThreadPriority(GetCurrentThread()) };
        let (for_worker, options) = (Arc::clone(&shared), input.options);
        let made = std::thread::Builder::new()
            .name("victory audio decode".into())
            .spawn(move || {
                // (THREAD_PRIORITY_ERROR_RETURN: left as it is.)
                if priority != 0x7FFF_FFFF {
                    // SAFETY: this thread.
                    unsafe { SetThreadPriority(GetCurrentThread(), priority) };
                }
                serve(&for_worker, streams, options);
            });
        match made {
            Ok(worker) => Some(worker),
            Err(e) => {
                tracing::warn!(error = %e, "audio decoder: no decoding thread, decoded at the call");
                lock(&shared).streams = (0..streams).map(|_| None).collect();
                None
            }
        }
    } else {
        None
    };
    let connection = Box::new(Connection {
        memory,
        layout,
        event,
        options: input.options,
        per_stream: input.commands_per_stream,
        shared,
        worker,
    });
    // SAFETY: checked non-null.
    unsafe {
        output.write(ConnectOutput {
            memory: memory.cast(),
            result_event: event,
        });
        handle.write(Box::into_raw(connection));
    }
    S_OK
}

pub extern "system" fn XApuDisconnect(handle: *mut Connection) -> HRESULT {
    if handle.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: made by `XApuConnect`; disconnected once.
    let mut connection = unsafe { Box::from_raw(handle) };
    // The thread runs what was queued (its output written, as it was at the
    // call before) and stops, before the memory and the event go.
    if let Some(worker) = connection.worker.take() {
        lock(&connection.shared).closing = true;
        connection.shared.queued.notify_all();
        let _ = worker.join();
    }
    if !connection.event.is_null() {
        // SAFETY: our event.
        unsafe { CloseHandle(connection.event) };
    }
    // SAFETY: allocated in `XApuConnect` with this layout.
    unsafe { std::alloc::dealloc(connection.memory, connection.layout) };
    S_OK
}

pub extern "system" fn XApuEnqueueCommand(
    handle: *mut Connection,
    command: *const CommandId,
    total: *mut u32,
) -> HRESULT {
    if handle.is_null() || command.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: a connection from `XApuConnect`; every command starts with an id.
    let (connection, id) = unsafe { (&*handle, command.read_unaligned()) };
    let threaded = connection.worker.is_some();
    let mut state = lock(&connection.shared);
    let stream = id.stream as usize;
    if stream >= state.queued.len() {
        return INVALID_STREAM;
    }
    if state.queued[stream] >= connection.per_stream {
        return QUEUE_FULL;
    }
    let queued = match id.kind {
        // SAFETY: an activate command is this struct.
        ACTIVATE => Command::Activate(id, unsafe { command.cast::<Activate>().read_unaligned() }.channels),
        DEACTIVATE => Command::Deactivate(id),
        RESET => Command::Reset(id),
        NOTIFY => Command::Notify(id),
        PROCESS => {
            // SAFETY: a process command is this struct.
            let process = unsafe { command.cast::<Process>().read_unaligned() };
            let copy = if threaded { title_packet(&process).map(Box::from) } else { None };
            Command::Process(process, copy)
        }
        _ => return INVALID_COMMAND,
    };
    if threaded {
        state.waiting.push_back(queued);
        METER.depth(state.unmade());
    } else {
        let state = &mut *state;
        let result = run(&mut state.streams, &mut Vec::new(), connection.options, queued);
        state.results.push_back(result);
    }
    state.queued[stream] += 1;
    state.commands = state.commands.wrapping_add(1);
    if !total.is_null() {
        // SAFETY: optional out parameter.
        unsafe { total.write(state.commands) };
    }
    drop(state);
    if threaded {
        connection.shared.queued.notify_one();
    }
    // (At the call either way, as when the result was made inside it: a
    // title waiting on the event then dequeues, which waits for the result.)
    if id.options & SIGNAL != 0 && !connection.event.is_null() {
        // SAFETY: our event.
        unsafe { SetEvent(connection.event) };
    }
    S_OK
}

/// The decoding thread of a connection: runs the commands queued, in order,
/// on the decoders of its `streams`, until the connection goes and nothing
/// is left to run.
fn serve(shared: &Shared, streams: usize, options: u32) {
    let mut decoders: Vec<Option<OpusDecoder>> = (0..streams).map(|_| None).collect();
    let mut pcm = Vec::new();
    let mut state = lock(shared);
    loop {
        let Some(command) = state.waiting.pop_front() else {
            if state.closing {
                return;
            }
            state = shared.queued.wait(state).unwrap_or_else(|e| e.into_inner());
            continue;
        };
        state.running = true;
        drop(state);
        let began = Instant::now();
        let result = run(&mut decoders, &mut pcm, options, command);
        METER.ran(began.elapsed());
        state = lock(shared);
        state.running = false;
        state.results.push_back(result);
        shared.made.notify_all();
    }
}

/// The packet of a process command in the title's memory; `None` where the
/// command names none (its result then says `E_INVALIDARG`, [`process`]).
fn title_packet<'a>(command: &Process) -> Option<&'a [u8]> {
    let (input, input_length, output) = (command.input, command.input_length, command.output);
    if input.is_null() || output.is_null() || input_length == 0 {
        return None;
    }
    // SAFETY: the title's packet in its connection memory.
    Some(unsafe { std::slice::from_raw_parts(input, input_length as usize) })
}

/// Runs one command on `decoders`; its result.
fn run(decoders: &mut [Option<OpusDecoder>], pcm: &mut Vec<f32>, options: u32, command: Command) -> ApuResult {
    let id = match &command {
        Command::Activate(id, _) | Command::Deactivate(id) | Command::Reset(id) | Command::Notify(id) => *id,
        Command::Process(p, _) => p.id,
    };
    let stream = id.stream as usize;
    let mut result = ApuResult {
        id,
        state: 0,
        state_data: 0,
        usec: 0,
        error: S_OK,
        frames: 0,
        output_length: 0,
        output: std::ptr::null_mut(),
        pitch: 1.0,
        input_length: 0,
        input: std::ptr::null(),
    };
    let decoder = &mut decoders[stream];
    match command {
        Command::Activate(_, channels) => {
            tracing::debug!(stream, channels, "Opus stream activated");
            result.error = if decoder.is_some() {
                ALREADY_ACTIVE
            } else if !(1..=2).contains(&channels) {
                E_INVALIDARG
            } else {
                match OpusDecoder::new(48_000, channels as usize) {
                    Ok(d) => {
                        *decoder = Some(d);
                        S_OK
                    }
                    Err(_) => E_INVALIDARG,
                }
            };
        }
        Command::Deactivate(_) => *decoder = None,
        Command::Reset(_) => {
            if let Some(d) = decoder {
                let _ = d.reset_state();
            }
        }
        Command::Notify(_) => {}
        Command::Process(command, copy) => match decoder {
            Some(d) => {
                let packet = match &copy {
                    Some(copy) => Some(&copy[..]),
                    None => title_packet(&command),
                };
                process(d, pcm, options, &command, packet, &mut result);
            }
            None => result.error = INVALID_STREAM,
        },
    }
    result
}

/// Decodes one packet (`packet`, the command's own or a copy of it) into the
/// command's output buffer, keeping the frames from `first_frame` on, at most
/// `frame_count` of them. `pcm`: room for the decoder's output, kept by the
/// caller between packets.
fn process(
    decoder: &mut OpusDecoder,
    pcm: &mut Vec<f32>,
    options: u32,
    command: &Process,
    packet: Option<&[u8]>,
    result: &mut ApuResult,
) {
    let channels = decoder.channels();
    let (input, input_length) = (command.input, command.input_length);
    let (output, output_length) = (command.output, command.output_length);
    result.input = input;
    result.input_length = input_length;
    result.output = output;
    let Some(packet) = packet else {
        result.error = E_INVALIDARG;
        return;
    };
    // (Zeros, as a new buffer was before: the decoder is not relied on to
    // write every sample it is given room for.)
    pcm.clear();
    pcm.resize(MAX_FRAMES * channels, 0.0);
    let pcm = &mut pcm[..];
    let decoded = match decoder.decode(packet, MAX_FRAMES, pcm) {
        Ok(n) => n,
        Err(_) => {
            result.error = BAD_PACKET;
            return;
        }
    };
    let first = (command.first_frame as usize).min(decoded);
    let frames = (decoded - first)
        .min(command.frame_count as usize)
        .min(output_length as usize / (4 * channels));
    let kept = &pcm[first * channels..(first + frames) * channels];
    let bytes = frames * channels * 4;
    if bytes > 0 {
        // SAFETY: `output` is non-null and holds at least `bytes <= output_length` bytes;
        // writing raw bytes avoids requiring 4-byte alignment on the title's `*mut u8`.
        let out = unsafe { std::slice::from_raw_parts_mut(output, bytes) };
        if options & DEINTERLEAVED_OUTPUT != 0 && channels == 2 {
            let (left, right) = out.split_at_mut(frames * 4);
            let (left, _) = left.as_chunks_mut::<4>();
            let (right, _) = right.as_chunks_mut::<4>();
            for (i, frame) in kept.as_chunks::<2>().0.iter().enumerate() {
                left[i] = frame[0].to_le_bytes();
                right[i] = frame[1].to_le_bytes();
            }
        } else {
            for (dst, &sample) in out.as_chunks_mut::<4>().0.iter_mut().zip(kept) {
                *dst = sample.to_le_bytes();
            }
        }
    }
    result.frames = frames as u32;
    result.output_length = bytes as u32;
}

pub extern "system" fn XApuDequeueResult(handle: *mut Connection, out: *mut ApuResult) -> HRESULT {
    if handle.is_null() || out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: a connection from `XApuConnect`.
    let shared = unsafe { &(*handle).shared };
    let mut state = lock(shared);
    // Not made yet by the decoding thread: the title waits for it here, as
    // it would have waited inside the call that queued it.
    if state.results.is_empty() && state.unmade() > 0 {
        let began = Instant::now();
        while state.results.is_empty() && state.unmade() > 0 {
            state = shared.made.wait(state).unwrap_or_else(|e| e.into_inner());
        }
        METER.waited(began.elapsed());
    }
    let Some(result) = state.results.pop_front() else {
        return PENDING_RESULTS;
    };
    let stream = result.id.stream as usize;
    state.queued[stream] -= 1;
    state.dequeued = state.dequeued.wrapping_add(1);
    // SAFETY: the title passes room for one result.
    unsafe { out.write_unaligned(result) };
    S_OK
}

pub extern "system" fn XApuGetResultCount(handle: *mut Connection, total: *mut u32) -> u32 {
    if handle.is_null() {
        return 0;
    }
    // SAFETY: a connection from `XApuConnect`.
    let state = lock(unsafe { &(*handle).shared });
    if !total.is_null() {
        // SAFETY: optional out parameter.
        unsafe { total.write(state.dequeued) };
    }
    // (Those the thread has not made yet count: each was made inside the
    // call that queued it before, and the dequeue waits for it.)
    (state.results.len() + state.unmade()) as u32
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "apu",
        dlls: &["xapu.dll"],
        exports: vec![
            hle_export!(XApuConnect),
            hle_export!(XApuDisconnect),
            hle_export!(XApuEnqueueCommand),
            hle_export!(XApuDequeueResult),
            hle_export!(XApuGetResultCount),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opus_pure::{Application, OpusEncoder};

    fn id(kind: u32, stream: u32) -> CommandId {
        CommandId {
            kind,
            stream,
            sequence: 7,
            options: 0,
            context: 0x1234,
        }
    }

    /// Both ways: decoded at the call, and by the decoding thread
    /// (`VICTORY_APU_DECODE_THREAD`), which the title must not tell apart.
    #[test]
    fn decodes_opus_as_the_title_drives_it() {
        decodes_opus_as_the_title_drives_it_with(false);
        decodes_opus_as_the_title_drives_it_with(true);
    }

    fn decodes_opus_as_the_title_drives_it_with(threaded: bool) {
        assert_eq!(size_of::<ApuResult>(), 0x50);
        // 256 mono/stereo streams, two commands each, as the title connects.
        let input = ConnectInput {
            process: DECODE_OPUS,
            streams: 256,
            commands_per_stream: 2,
            memory: 0x10_4000,
            frames_per_output: 0,
            options: 1,
        };
        let mut output = ConnectOutput {
            memory: std::ptr::null_mut(),
            result_event: std::ptr::null_mut(),
        };
        let mut handle = std::ptr::null_mut();
        assert_eq!(connect(&input, &mut output, &mut handle, threaded), S_OK);
        let base = output.memory.cast::<u8>();

        let activate = Activate {
            id: id(ACTIVATE, 3),
            channels: 2,
            init_length: 0,
            init: std::ptr::null(),
            start_pitch: 1.0,
            processing_length: 0,
            processing: std::ptr::null_mut(),
        };
        assert_eq!(
            XApuEnqueueCommand(handle, (&raw const activate).cast(), std::ptr::null_mut()),
            S_OK
        );

        // A 20 ms stereo packet of a 440 Hz tone.
        let tone: Vec<f32> = (0..960 * 2)
            .map(|i| ((i / 2) as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin() * 0.5)
            .collect();
        let mut encoder = OpusEncoder::new(48_000, 2, Application::Audio).unwrap();
        let mut packet = [0u8; 1500];
        let n = encoder.encode(&tone, 960, &mut packet).unwrap();
        // SAFETY: inside the connection memory.
        unsafe { std::ptr::copy_nonoverlapping(packet.as_ptr(), base, n) };
        let process = Process {
            id: id(PROCESS, 3),
            pitch_ramp: 0.0,
            target_pitch: 1.0,
            first_frame: 0,
            frame_count: 960,
            input_length: n as u32,
            input: base,
            output_length: 0xf00 * 2,
            output: base.wrapping_add(0x14000),
        };
        let mut total = 0;
        assert_eq!(
            XApuEnqueueCommand(handle, (&raw const process).cast(), &mut total),
            S_OK
        );
        assert_eq!(total, 2);
        // Two results queued for stream 3: its queue is full.
        assert_eq!(
            XApuEnqueueCommand(handle, (&raw const process).cast(), &mut total),
            QUEUE_FULL
        );
        assert_eq!(XApuGetResultCount(handle, std::ptr::null_mut()), 2);

        let mut result = std::mem::MaybeUninit::<ApuResult>::zeroed();
        assert_eq!(XApuDequeueResult(handle, result.as_mut_ptr()), S_OK);
        // SAFETY: written above.
        let first = unsafe { result.assume_init() };
        let (kind, error, context) = (first.id.kind, first.error, first.id.context);
        assert_eq!((kind, error, context), (ACTIVATE, S_OK, 0x1234));
        assert_eq!(XApuDequeueResult(handle, result.as_mut_ptr()), S_OK);
        // SAFETY: written above.
        let decoded = unsafe { result.assume_init() };
        let (kind, error, frames, length) = (
            decoded.id.kind,
            decoded.error,
            decoded.frames,
            decoded.output_length,
        );
        assert_eq!((kind, error, frames, length), (PROCESS, S_OK, 960, 960 * 8));
        // SAFETY: the decoder wrote 960 stereo frames there.
        let pcm =
            unsafe { std::slice::from_raw_parts(base.wrapping_add(0x14000).cast::<f32>(), 1920) };
        let energy: f32 = pcm.iter().map(|s| s * s).sum::<f32>() / 1920.0;
        assert!(energy > 0.01, "decoded a tone, energy {energy}");
        assert_eq!(
            XApuDequeueResult(handle, result.as_mut_ptr()),
            PENDING_RESULTS
        );
        let mut dequeued = 0;
        assert_eq!(XApuGetResultCount(handle, &mut dequeued), 0);
        assert_eq!(dequeued, 2);

        // A process on a stream that was never activated fails in its result.
        let mut stray = process;
        stray.id.stream = 4;
        assert_eq!(
            XApuEnqueueCommand(handle, (&raw const stray).cast(), &mut total),
            S_OK
        );
        assert_eq!(XApuDequeueResult(handle, result.as_mut_ptr()), S_OK);
        // SAFETY: written above.
        let error = unsafe { result.assume_init() }.error;
        assert_eq!(error, INVALID_STREAM);
        assert_eq!(XApuDisconnect(handle), S_OK);
    }

    #[test]
    fn decodes_into_unaligned_output_interleaved_and_deinterleaved() {
        decodes_into_unaligned_output_with(false);
        decodes_into_unaligned_output_with(true);
    }

    fn decodes_into_unaligned_output_with(threaded: bool) {
        let tone: Vec<f32> = (0..960 * 2)
            .map(|i| {
                let phase = (i / 2) as f32 * std::f32::consts::TAU / 48_000.0;
                if i % 2 == 0 {
                    (phase * 440.0).sin() * 0.5
                } else {
                    (phase * 880.0).sin() * 0.25
                }
            })
            .collect();
        let mut encoder = OpusEncoder::new(48_000, 2, Application::Audio).unwrap();
        let mut packet = [0u8; 1500];
        let n = encoder.encode(&tone, 960, &mut packet).unwrap();

        for (options, deinterleaved) in [(0u32, false), (DEINTERLEAVED_OUTPUT, true)] {
            let input = ConnectInput {
                process: DECODE_OPUS,
                streams: 4,
                commands_per_stream: 4,
                memory: 0x4_0000,
                frames_per_output: 0,
                options,
            };
            let mut output = ConnectOutput {
                memory: std::ptr::null_mut(),
                result_event: std::ptr::null_mut(),
            };
            let mut handle = std::ptr::null_mut();
            assert_eq!(connect(&input, &mut output, &mut handle, threaded), S_OK);
            let base = output.memory.cast::<u8>();

            // Invalid channel counts fail cleanly without activating the stream.
            for bad_channels in [0u32, 3, u32::MAX] {
                let bad = Activate {
                    id: id(ACTIVATE, 0),
                    channels: bad_channels,
                    init_length: 0,
                    init: std::ptr::null(),
                    start_pitch: 1.0,
                    processing_length: 0,
                    processing: std::ptr::null_mut(),
                };
                assert_eq!(
                    XApuEnqueueCommand(handle, (&raw const bad).cast(), std::ptr::null_mut()),
                    S_OK
                );
                let mut res = std::mem::MaybeUninit::<ApuResult>::zeroed();
                assert_eq!(XApuDequeueResult(handle, res.as_mut_ptr()), S_OK);
                // SAFETY: written by `XApuDequeueResult`.
                let err = unsafe { res.assume_init() }.error;
                assert_eq!(err, E_INVALIDARG, "channels={bad_channels}");
            }

            // Activate two identical stereo decoders so aligned and unaligned outputs match bit-for-bit.
            for stream in [0u32, 1] {
                let activate = Activate {
                    id: id(ACTIVATE, stream),
                    channels: 2,
                    init_length: 0,
                    init: std::ptr::null(),
                    start_pitch: 1.0,
                    processing_length: 0,
                    processing: std::ptr::null_mut(),
                };
                assert_eq!(
                    XApuEnqueueCommand(handle, (&raw const activate).cast(), std::ptr::null_mut()),
                    S_OK
                );
                let mut res = std::mem::MaybeUninit::<ApuResult>::zeroed();
                assert_eq!(XApuDequeueResult(handle, res.as_mut_ptr()), S_OK);
                // SAFETY: written by `XApuDequeueResult`.
                let err = unsafe { res.assume_init() }.error;
                assert_eq!(err, S_OK);
            }

            // SAFETY: inside the connection memory.
            unsafe { std::ptr::copy_nonoverlapping(packet.as_ptr(), base, n) };
            let aligned_out = base.wrapping_add(0x10000);
            let unaligned_out = base.wrapping_add(0x20001); // 1 mod 4: misaligned for f32

            for (stream, out_ptr, frame_count) in [
                (0u32, aligned_out, 960u32),
                (1u32, unaligned_out, 960u32),
                (1u32, base.wrapping_add(0x30003), 0u32), // zero frames at misaligned ptr
            ] {
                let proc_cmd = Process {
                    id: id(PROCESS, stream),
                    pitch_ramp: 0.0,
                    target_pitch: 1.0,
                    first_frame: 0,
                    frame_count,
                    input_length: n as u32,
                    input: base,
                    output_length: 960 * 8,
                    output: out_ptr,
                };
                assert_eq!(
                    XApuEnqueueCommand(handle, (&raw const proc_cmd).cast(), std::ptr::null_mut()),
                    S_OK
                );
                let mut res = std::mem::MaybeUninit::<ApuResult>::zeroed();
                assert_eq!(XApuDequeueResult(handle, res.as_mut_ptr()), S_OK);
                // SAFETY: written by `XApuDequeueResult`.
                let decoded = unsafe { res.assume_init() };
                let (err, frames, len) = (decoded.error, decoded.frames, decoded.output_length);
                assert_eq!((err, frames, len), (S_OK, frame_count, frame_count * 8));
            }

            // SAFETY: both output regions are inside connection memory and hold 960 * 8 bytes.
            let (aligned_bytes, unaligned_bytes) = unsafe {
                (
                    std::slice::from_raw_parts(aligned_out, 960 * 8),
                    std::slice::from_raw_parts(unaligned_out, 960 * 8),
                )
            };
            assert_eq!(
                unaligned_bytes, aligned_bytes,
                "unaligned output must match aligned output (deinterleaved={deinterleaved})"
            );
            let samples: Vec<f32> = unaligned_bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| f32::from_le_bytes(*c))
                .collect();
            let energy: f32 = samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32;
            assert!(
                energy > 0.01,
                "expected decoded tone (deinterleaved={deinterleaved}), energy={energy}"
            );
            assert_eq!(XApuDisconnect(handle), S_OK);
        }
    }

    /// The decoding thread gives what decoding at the call gives: with
    /// two streams' packets queued before any result is dequeued, the same
    /// results in the same order and the same bytes of output, though the
    /// title writes its packet place again after each call; the counts and
    /// the event are as at the call. A connection that goes with results not
    /// dequeued (the thread still at work) goes cleanly.
    #[test]
    fn the_decoding_thread_gives_what_the_call_gave() {
        let mut encoder = OpusEncoder::new(48_000, 2, Application::Audio).unwrap();
        // Eight 20 ms stereo packets of a rising tone.
        let packets: Vec<Vec<u8>> = (0..8)
            .map(|k| {
                let hz = 220.0 + 110.0 * k as f32;
                let tone: Vec<f32> = (0..960 * 2)
                    .map(|i| ((k * 960 + i / 2) as f32 * hz * std::f32::consts::TAU / 48_000.0).sin() * 0.4)
                    .collect();
                let mut packet = [0u8; 1500];
                let n = encoder.encode(&tone, 960, &mut packet).unwrap();
                packet[..n].to_vec()
            })
            .collect();
        let at_call = queued_then_dequeued(false, &packets, true);
        let threaded = queued_then_dequeued(true, &packets, true);
        assert_eq!(at_call, threaded);
        assert_eq!(at_call.0.len(), 10);
        assert!(at_call.0.iter().filter(|r| r.0 == PROCESS).all(|r| r.2 == S_OK && r.3 == 960));
        assert!(at_call.1.iter().any(|&b| b != 0));
        queued_then_dequeued(true, &packets, false);
    }

    /// Activates streams 1 and 2, queues `packets` on them in turns (each
    /// written into one packet place, which is written again after the
    /// call), checks the count and the event after each call, then (with
    /// `dequeue`) dequeues every result. The results (kind, sequence, error,
    /// frames, bytes) and the output bytes, read before the connection goes.
    #[allow(clippy::type_complexity)]
    fn queued_then_dequeued(threaded: bool, packets: &[Vec<u8>], dequeue: bool) -> (Vec<(u32, u32, i32, u32, u32)>, Vec<u8>) {
        use windows_sys::Win32::System::Threading::WaitForSingleObject;
        let input = ConnectInput {
            process: DECODE_OPUS,
            streams: 4,
            commands_per_stream: 8,
            memory: 0x8_0000,
            frames_per_output: 0,
            options: RESULT_EVENT,
        };
        let mut output = ConnectOutput { memory: std::ptr::null_mut(), result_event: std::ptr::null_mut() };
        let mut handle = std::ptr::null_mut();
        assert_eq!(connect(&input, &mut output, &mut handle, threaded), S_OK);
        let base = output.memory.cast::<u8>();
        let outputs = base.wrapping_add(0x1_0000);
        let mut queued = 0u32;
        for stream in [1u32, 2] {
            let activate = Activate {
                id: id(ACTIVATE, stream),
                channels: 2,
                init_length: 0,
                init: std::ptr::null(),
                start_pitch: 1.0,
                processing_length: 0,
                processing: std::ptr::null_mut(),
            };
            assert_eq!(XApuEnqueueCommand(handle, (&raw const activate).cast(), std::ptr::null_mut()), S_OK);
            queued += 1;
        }
        for (k, packet) in packets.iter().enumerate() {
            // SAFETY: inside the connection memory.
            unsafe { std::ptr::copy_nonoverlapping(packet.as_ptr(), base, packet.len()) };
            let mut command = Process {
                id: id(PROCESS, 1 + k as u32 % 2),
                pitch_ramp: 0.0,
                target_pitch: 1.0,
                first_frame: 0,
                frame_count: 960,
                input_length: packet.len() as u32,
                input: base,
                output_length: 960 * 8,
                output: outputs.wrapping_add(k * 960 * 8),
            };
            command.id.options = SIGNAL;
            command.id.sequence = k as u32;
            let mut total = 0;
            assert_eq!(XApuEnqueueCommand(handle, (&raw const command).cast(), &mut total), S_OK);
            queued += 1;
            assert_eq!(total, queued);
            // The packet place is the title's again once the call returned.
            // SAFETY: inside the connection memory.
            unsafe { std::ptr::write_bytes(base, 0xA5, packet.len()) };
            // The event is set at the call (auto-reset: taken here), the
            // result counted.
            // SAFETY: the connection's event.
            assert_eq!(unsafe { WaitForSingleObject(output.result_event, 0) }, 0);
            assert_eq!(XApuGetResultCount(handle, std::ptr::null_mut()), queued);
        }
        let mut results = Vec::new();
        let mut bytes = Vec::new();
        if dequeue {
            for _ in 0..queued {
                let mut result = std::mem::MaybeUninit::<ApuResult>::zeroed();
                assert_eq!(XApuDequeueResult(handle, result.as_mut_ptr()), S_OK);
                // SAFETY: written above.
                let r = unsafe { result.assume_init() };
                results.push((r.id.kind, r.id.sequence, r.error, r.frames, r.output_length));
            }
            let mut result = std::mem::MaybeUninit::<ApuResult>::zeroed();
            assert_eq!(XApuDequeueResult(handle, result.as_mut_ptr()), PENDING_RESULTS);
            let mut dequeued = 0;
            assert_eq!(XApuGetResultCount(handle, &mut dequeued), 0);
            assert_eq!(dequeued, queued);
            // SAFETY: inside the connection memory, written by the decoder.
            bytes = unsafe { std::slice::from_raw_parts(outputs, packets.len() * 960 * 8) }.to_vec();
        }
        assert_eq!(XApuDisconnect(handle), S_OK);
        (results, bytes)
    }
}
