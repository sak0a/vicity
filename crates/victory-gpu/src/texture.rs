//! Texture contents the title writes itself (decision 0007, "Texture
//! memory"): streamed pages, layout-library copies, movie frames, glyph
//! atlases. Such a texture lives in console memory in its tiled layout;
//! before a submission samples its host copy, the memory is detiled into a
//! staging buffer when its content changed, and the staging buffer is
//! copied into the host texture.
//!
//! "Changed" means a page of the memory was written since the last detiling
//! ([`crate::watch`]), in write-watched memory; in physical-page views,
//! which cannot be watched, a content hash of the whole memory at every
//! submission that samples it.
//!
//! shortcut: a change detiles the whole texture, not the pages written.
//! Only textures read through descriptor tables are brought up to date
//! (directly indexed views are not known per draw); plane 0 is uploaded
//! (every mip and array slice), depth and stencil planes are not.

pub(crate) mod ahead;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use windows::Win32::Graphics::Direct3D12::*;

use crate::host::{HostList, host};
use crate::object::This;

macro_rules! once {
    ($($arg:tt)*) => {{
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::warn!($($arg)*));
    }};
}

/// A texture's upload state: the staging buffer laid out as the host
/// texture's subresources, and what was last detiled.
pub(crate) struct Staging {
    /// A buffer of its own, or the block [`Staging::piece`] is part of.
    buffer: ID3D12Resource,
    /// Where in `buffer` it begins (the footprints count from there).
    base: u64,
    /// Back in the pool with the last list that names it.
    _piece: Option<crate::pool::StagingPiece>,
    data: *mut u8,
    footprints: Vec<D3D12_PLACED_SUBRESOURCE_FOOTPRINT>,
    rows: Vec<u32>,
    layout: victory_formats::texture::Layout,
    /// Mips per array slice, of the title's texture.
    mips: u32,
    /// The first of them that is read and uploaded
    /// (`crate::resource::held_only`), the one the host copy begins at, and
    /// the bytes of title memory read.
    first: u32,
    level0: u32,
    read: usize,
    /// Which host copy it uploads into, and what that is told to hold.
    serial: u64,
    holds: Arc<crate::resource::Holds>,
    levels: Arc<crate::resource::HeldLevels>,
    /// Of what was detiled last, the digests of its later levels
    /// ([`level_digests`]).
    parts: Mutex<Vec<(usize, Digest)>>,
    /// Made by the pass over textures picked by index, for one upload
    /// ([`once`]): read when the list is submitted, and never looked at again.
    once: std::sync::atomic::AtomicBool,
    /// The staging buffer's bytes (counted in `STAGED` while it lives).
    bytes: u64,
    /// The title texture's shape, for `crate::texstore`.
    shape: crate::texstore::Shape,
    memory: *const u8,
    last: Mutex<Last>,
    /// Whether the staging buffer was detiled since a list's prelude last
    /// uploaded it, and whether one has uploaded it at all: a list's prelude
    /// records `CopyTextureRegion` at submission time (after `refresh()`)
    /// only when `!uploaded || dirty`.
    dirty: std::sync::atomic::AtomicBool,
    uploaded: std::sync::atomic::AtomicBool,
    /// When a list last recorded a use of it (`crate::host::moment`).
    used: std::sync::atomic::AtomicU64,
    /// How many bytes of the texture's memory were mapped when a list last
    /// recorded an upload of it ([`fill_unlocked`]; 0: not asked).
    expected: std::sync::atomic::AtomicU64,
    /// Levels on demand (`crate::tiles`): the texture's host copy was made
    /// without memory of its own when the staging buffer was made.
    on_demand: bool,
    /// For such a texture: the levels that were the title's at the last
    /// detiling (a bit a level; the staging buffer holds zeros for the
    /// others), and what that was judged by ([`Staging::judgement`]).
    detiled: std::sync::atomic::AtomicU32,
    judged: [std::sync::atomic::AtomicU64; 2],
    /// For such a texture: when an upload last left a held level without
    /// tiles (`crate::host::moment`, never 0; 0: none did). The upload is
    /// recorded again about a second later if the card has room by then
    /// ([`upload`]).
    waiting: std::sync::atomic::AtomicU64,
    /// The levels its host copy may take from the one it replaced, on the
    /// card ([`card_offer`], `VICTORY_KEEP_LEVELS`).
    card: Mutex<Card>,
    /// Made for a host copy that replaced one with fewer levels, and not
    /// uploaded yet: its first upload is counted in [`KEEP`].
    replacing: std::sync::atomic::AtomicBool,
    /// The asking (`crate::watch::next_asking`) numbered before its last
    /// refresh read title memory, and that of the refresh that filled it
    /// last, if it read the texture whole (0: not known):
    /// `crate::resource::there_now`.
    began: std::sync::atomic::AtomicU64,
    read_at: std::sync::atomic::AtomicU64,
}

/// Whether a host copy that replaces one with fewer levels
/// (`crate::resource::want_level`) takes the levels both have from the old
/// one, copied on the card, when the title has not written them since the
/// old one was filled; only the new levels are then detiled and uploaded
/// from title memory (`VICTORY_KEEP_LEVELS=0`: every level is, as before;
/// A/B-able with `VICTORY_AB=<s>,VICTORY_KEEP_LEVELS`). While the player
/// drives about 38 host copies a second are replaced, each detiled and
/// uploaded whole again.
pub(crate) fn keep_levels() -> bool {
    crate::toggled!("VICTORY_KEEP_LEVELS")
}

/// Since the start, of the host copies that replaced one with fewer levels
/// ([`keep_levels`]): first uploads that took levels from the old copy on
/// the card; levels so copied; levels detiled and uploaded from title
/// memory by first uploads (with or without a copy on the card); uploads
/// that could not take the old copy's levels (written since, unlike, or not
/// known to hold what title memory holds) and took them from title memory.
pub(crate) static KEEP: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// The levels from `from` on (the title's numbers) that a host copy may take
/// from `old`, the one it replaced: `old` was last filled from the first
/// `prefix` bytes of title memory, whose digest was `held`.
pub(crate) struct Kept {
    old: Arc<crate::resource::HostTexture>,
    from: u32,
    held: Digest,
    prefix: usize,
}

/// [`Staging::card`].
enum Card {
    None,
    /// Until the first detiling, which looks whether title memory still
    /// holds what the old copy was filled from.
    Offered(Kept),
    /// It did: those levels were not detiled, and the upload copies them
    /// from the old copy.
    Kept(Kept),
}

/// What a list's prelude copies on the card for an upload
/// ([`PreludeUpload::card`]): the levels from `from` on, from `old`, which
/// it moves to the copy source state and holds until the list has run.
pub(crate) struct CardCopy {
    pub(crate) old: Arc<crate::resource::HostTexture>,
    from: u32,
}

/// What a host copy made for `copy` (description `d`, levels from `level0`
/// to `mips` of the title's, of which those from `first` on are read: the
/// first `read` bytes of title memory, laid out as `layout`) may take on the
/// card from the copy it replaced: the levels from the first one the old
/// copy was last filled from, if it is alike in all but its levels (format,
/// flags, one 2D layer, one sample, and those levels of the same size) and
/// it is known what it was filled from. Anything else, a texture made level
/// by level, an XOR layout, layers or volumes among them: `None`, and the
/// texture is uploaded whole as before.
#[allow(clippy::too_many_arguments)]
fn card_offer(
    copy: &crate::resource::HostTexture,
    layout: &victory_formats::texture::Layout,
    d: &D3D12_RESOURCE_DESC,
    level0: u32,
    mips: u32,
    first: u32,
    read: usize,
    on_demand: bool,
) -> Option<Kept> {
    if !keep_levels() {
        return None;
    }
    let old = copy.before.lock().unwrap_or_else(|e| e.into_inner()).as_ref()?.upgrade()?;
    let offer = (|| {
        const TITLE_WRITTEN_ONLY: u32 = 0x7;
        if on_demand
            || copy.tiled.is_some()
            || old.tiled.is_some()
            || copy.flags() & TITLE_WRITTEN_ONLY != 0
            || old.flags() & TITLE_WRITTEN_ONLY != 0
            || layout.slices != 1
            || layout.desc.swizzle.xor()
        {
            return None;
        }
        let (from, held) = (*old.holds.lock().unwrap_or_else(|e| e.into_inner()))?;
        // SAFETY: a live resource.
        let od = unsafe { old.texture.GetDesc() };
        let one = |d: &D3D12_RESOURCE_DESC| {
            d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D && d.DepthOrArraySize == 1 && d.SampleDesc.Count == 1
        };
        if !one(d)
            || !one(&od)
            || od.Format != d.Format
            || od.Flags != d.Flags
            || old.base + u32::from(od.MipLevels) != mips
            || from < old.base
            || from < level0
            // (The bytes read hold those the old copy was filled from.)
            || from < first
            || from >= mips
        {
            return None;
        }
        let side = |whole: u64, level: u32| (whole >> level).max(1);
        let alike = (from..mips).all(|level| {
            let (i, j) = (level - old.base, level - level0);
            side(od.Width, i) == side(d.Width, j) && side(u64::from(od.Height), i) == side(u64::from(d.Height), j)
        });
        let prefix = layout.bytes_from(from) as usize;
        (alike && prefix > 0 && prefix <= read).then_some((from, held, prefix))
    })();
    match offer {
        Some((from, held, prefix)) => Some(Kept { old, from, held, prefix }),
        None => {
            KEEP[3].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            None
        }
    }
}

/// What a texture's staging buffer holds: the hash of the memory detiled
/// (memory not watched), or the write-watch asking it was detiled after.
#[derive(Default)]
struct Last {
    hash: Option<Digest>,
    asked: u64,
    /// The frame a partly mapped texture was last read in.
    partial: Option<u64>,
    /// Until this frame a guarded texture is hashed at every check: its
    /// first checks, and after the hash found a change the guard had not
    /// seen ([`hot_textures`]). 0: not checked under the guard yet.
    hot_until: u64,
}

/// Frames a guarded texture is hashed at every check from its first check,
/// and after the hash found a change the guard did not see.
const HOT_FRAMES: u64 = 64;

/// Whether a guarded texture whose memory the hash found changed although
/// the guard saw no write is hashed at every check for a while
/// ([`HOT_FRAMES`]), not every eighth frame. A title that writes such a
/// texture through another view of its pages (the guard sees none of it)
/// every frame, a video's frames in a ring of three, showed each one up
/// to eight frames late and in turns: the boot logo video and the loading
/// animation flickered between old and new pictures (fx-flicker run 1441:
/// the presented picture cycled through three, a new one every eight
/// frames). A texture also starts hot, for the ones written that way from
/// the start (the six-star screen of the first seconds, which the hash
/// never caught changing). `VICTORY_TEXTURE_HOT=0`: every eighth frame
/// only, as before.
/// The overlay's menu turns it on and off while playing.
fn hot_textures() -> bool {
    crate::live::TEXTURE_HOT.get()
}

// SAFETY: the staging mapping is written only at submission, under
// `last`'s lock; the title memory is only read.
unsafe impl Send for Staging {}
// SAFETY: as above.
unsafe impl Sync for Staging {}

static STAGING: Mutex<Option<HashMap<usize, Arc<Staging>>>> = Mutex::new(None);

/// The buffer a texture the host writes is copied through into the texture
/// of a view the title placed in its memory in another format
/// ([`alias`]): every level of every layer as each of the two formats lays
/// it out for a copy (the same bytes: the texels are as wide), the written
/// texture's layout first.
struct Through {
    /// When a copy through it was last recorded (`crate::host::moment`).
    used: std::sync::atomic::AtomicU64,
    /// The bytes one copy moves (the buffer's size, when there is one).
    bytes: u64,
    /// `None`: the pair is copied from texture to texture ([`alias_direct`]),
    /// and no buffer is made.
    buffer: Option<ID3D12Resource>,
    parts: Vec<(
        D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
        D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    )>,
}

/// The most levels times layers [`alias`] copies (a cube of nine levels).
const ALIAS_PARTS: u32 = 54;

// SAFETY: a device-local buffer only lists record copies with.
unsafe impl Send for Through {}
// SAFETY: as above.
unsafe impl Sync for Through {}

/// The copy buffers of [`alias`], by the placed view's texture.
static THROUGH: Mutex<Option<HashMap<usize, Arc<Through>>>> = Mutex::new(None);

/// The buffers of [`alias`] alive, and their bytes (pairs copied from
/// texture to texture have none).
pub(crate) fn through_bytes() -> (usize, u64) {
    let map = THROUGH.lock().unwrap_or_else(|e| e.into_inner());
    map.as_ref().map_or((0, 0), |map| {
        let with: Vec<u64> = map.values().filter(|t| t.buffer.is_some()).map(|t| t.bytes).collect();
        (with.len(), with.iter().sum())
    })
}

/// Whether the host copies a texture of format `written` into one of format
/// `read` texel for texel, bits unchanged, with no buffer between. Direct3D
/// copies between a few pairs of formats of one texel width ("format
/// conversion" since 10.1): R32_UINT or R32_SINT and R9G9B9E5_SHAREDEXP among
/// them. That is what every aliased view of the title's is: R32_UINT (42)
/// written, read as R9G9B9E5 (67). Only that pair is taken here (as the
/// sibling fork does); R32_FLOAT is not in the table.
fn direct_pair(written: i32, read: i32) -> bool {
    const R32_UINT: i32 = 42;
    const R32_SINT: i32 = 43;
    const R9G9B9E5: i32 = 67;
    matches!(written, R32_UINT | R32_SINT) && read == R9G9B9E5
}

/// Whether the copy behind an aliased view goes from texture to texture where
/// the host copies between the two formats ([`direct_pair`]), with no buffer
/// (`VICTORY_ALIAS_DIRECT`, on; `0`: through a buffer, as before). One copy
/// of each part instead of two, no buffer of the texture's size on the card
/// for each view (some 200 MB in all), two barriers fewer a copy. The sibling
/// fork measured -2.6 +-0.9 ms a frame with it (NVIDIA).
fn alias_direct() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("VICTORY_ALIAS_DIRECT").is_none_or(|v| v != "0");
        tracing::info!("aliased views in another format: copied from texture to texture where the host allows it (VICTORY_ALIAS_DIRECT={})", u8::from(on));
        on
    })
}

/// Copies behind aliased views since the last line ([`alias_line`]): copied
/// from texture to texture, and their bytes; through a buffer, and theirs.
static ALIAS_COPIES: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// With relaxed format casting ([`cast_on`]), since the last line: reads of
/// aliased views served by a cast (no copy), then copies made all the same,
/// by [`Uncast`] (its number is the place).
static ALIAS_CAST: [std::sync::atomic::AtomicU64; 7] = [const { std::sync::atomic::AtomicU64::new(0) }; 7];

/// Since the start: views taken off the cast ([`crate::resource::uncast`]),
/// by [`Uncast`].
static CAST_EVENTS: [std::sync::atomic::AtomicU64; 7] = [const { std::sync::atomic::AtomicU64::new(0) }; 7];

/// For the lines of every second: the copies behind aliased views a frame.
pub(crate) fn alias_line(frames: f64) {
    use std::sync::atomic::Ordering::Relaxed;
    let [direct, direct_bytes, through, buffer_bytes] = [0, 1, 2, 3].map(|i| ALIAS_COPIES[i].swap(0, Relaxed) as f64 / frames);
    let cast: [f64; 7] = std::array::from_fn(|i| ALIAS_CAST[i].swap(0, Relaxed) as f64 / frames);
    if direct + through + cast[0] == 0.0 {
        return;
    }
    let mb = |b: f64| b / (1 << 20) as f64;
    let casting = if cast_on() {
        let events: [u64; 7] = std::array::from_fn(|i| CAST_EVENTS[i].load(Relaxed));
        let [refused, without] = [0, 1].map(|i| crate::resource::CAST_NOT_MADE[i].load(Relaxed));
        format!(
            "; relaxed format casting (VICTORY_ALIAS_CAST=1): {:.1} views served by a cast without a copy, {} textures made with the castable list ({:.0} MB), \
             copies made all the same by why: driver refused the list {:.1}, view refused {:.1}, texture existed without the list {:.1}, read while written {:.1}, \
             host library {:.1}, other {:.1}; since the start: views taken off the cast for view refused {}, read while written {}, host library {}, \
             another texture at their memory {}; textures the driver refused the list {}, made without it for their initial state {}",
            cast[0],
            crate::resource::CAST_TEXTURES[0].load(Relaxed),
            mb(crate::resource::CAST_TEXTURES[1].load(Relaxed) as f64),
            cast[Uncast::Refused as usize],
            cast[Uncast::View as usize],
            cast[Uncast::Without as usize],
            cast[Uncast::ReadWritten as usize],
            cast[Uncast::Library as usize],
            cast[Uncast::Other as usize],
            events[Uncast::View as usize],
            events[Uncast::ReadWritten as usize],
            events[Uncast::Library as usize],
            events[Uncast::Other as usize],
            refused,
            without,
        )
    } else {
        String::new()
    };
    tracing::info!(
        "aliased views copied per frame: {direct:.1} from texture to texture {:.1} MB, {through:.1} through a buffer {:.1} MB (VICTORY_ALIAS_DIRECT={}){casting}",
        mb(direct_bytes),
        mb(buffer_bytes),
        u8::from(alias_direct()),
    );
}

/// Whether the title's views of a texture in another format are views of
/// the texture itself, by relaxed format casting, not copies
/// (`VICTORY_ALIAS_CAST=1`; off by default).
///
/// The title writes R32_UINT textures (render targets and what shaders write)
/// and reads the same memory as R9G9B9E5 through views it places there
/// ([`crate::resource::alias_of`]); the console reads one memory. The host
/// had two textures and copied the written one into the read one before each
/// read: 84.5 copies and 363 MB a frame in the chapter 1 cutscene (run
/// ab36-r5-replace-diag), each with its barriers. With the switch, a texture
/// of the written format ([`cast_list`]) is made with both formats in its
/// castable list (`ID3D12Device10::CreateCommittedResource3`), and the view
/// placed in it has that texture as its own host copy
/// (`crate::resource` `cast_copy`): its shader views are views of it in the
/// read format, its barriers that texture's. Where that cannot be, the copy
/// is made as before and counted by why ([`Uncast`], [`alias_line`]).
///
/// Needs `D3D12_FEATURE_DATA_D3D12_OPTIONS12::RelaxedFormatCastingSupported`
/// and `ID3D12Device10`; without either the switch does nothing (said once).
/// Read once (not A/B-able: a phase change would leave slots on a texture
/// another one replaced). Off, nothing more is done than reading the switch
/// (and saying so); on, the driver is asked once.
pub(crate) fn cast_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let wanted = crate::switch::on("VICTORY_ALIAS_CAST");
        if !wanted {
            tracing::info!("aliased views by relaxed format casting (VICTORY_ALIAS_CAST=0): off, the views are copied");
            return false;
        }
        let relaxed = host().is_some_and(|host| {
            let mut o = D3D12_FEATURE_DATA_D3D12_OPTIONS12::default();
            // SAFETY: a feature structure of its size.
            let known = unsafe {
                host.device.CheckFeatureSupport(
                    D3D12_FEATURE_D3D12_OPTIONS12,
                    (&raw mut o).cast(),
                    size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS12>() as u32,
                )
            };
            known.is_ok() && o.RelaxedFormatCastingSupported.as_bool()
        });
        let device10 = crate::resource::device10().is_some();
        let on = relaxed && device10;
        tracing::info!(
            relaxed_format_casting = relaxed,
            device10,
            "aliased views by relaxed format casting (VICTORY_ALIAS_CAST=1): {}",
            if on {
                "on, the textures the title aliases are made castable and its views of them are views of the same texture"
            } else {
                "asked for, but the driver or the runtime does not offer it: nothing changes, the views are copied"
            },
        );
        on
    })
}

/// R32_UINT, R32_SINT and R9G9B9E5_SHAREDEXP (DXGI numbers).
const R32_UINT: u32 = 42;
const R32_SINT: u32 = 43;
const R9G9B9E5: u32 = 67;

/// Whether a view in format `read` of a texture written in format `written`
/// is served by relaxed format casting ([`cast_on`]): the pairs the copy
/// behind aliased views already takes as the same bits, texel for texel
/// ([`direct_pair`]: R32_UINT or R32_SINT written, R9G9B9E5 read). Both are
/// four bytes a texel, neither planar, compressed nor depth, as the castable
/// list asks.
pub(crate) fn cast_pair(written: u32, read: u32) -> bool {
    matches!(written, R32_UINT | R32_SINT) && read == R9G9B9E5
}

/// Whether a texture in `format` is read as another texture's view under
/// relaxed format casting ([`cast_pair`]'s read side).
pub(crate) fn cast_read_format(format: u32) -> bool {
    format == R9G9B9E5
}

/// The castable list a host texture of `format` with resource flags `flags`
/// (host numbering), `samples` per texel, is made with under relaxed format
/// casting: its own format and the one the title reads it in
/// ([`cast_pair`]). Only textures the host renders to or writes (the copy's
/// source is one: [`crate::resource::alias_of`]), not depth, one sample.
/// Every such texture gets it, not only those a view is placed in already:
/// its host copy is made at its first use, mostly before the title's first
/// read of a view placed in it; one made without could not be given it
/// later (its contents exist on the host alone).
pub(crate) fn cast_list(format: u32, flags: u32, samples: u32, buffer: bool) -> Option<[u32; 2]> {
    const TARGET: u32 = 0x1;
    const DEPTH: u32 = 0x2;
    const UNORDERED: u32 = 0x4;
    let written = !buffer && samples <= 1 && flags & DEPTH == 0 && flags & (TARGET | UNORDERED) != 0;
    (written && cast_pair(format, R9G9B9E5)).then_some([format, R9G9B9E5])
}

/// The barrier layout (`D3D12_BARRIER_LAYOUT`) a texture is made in through
/// the calls that take a castable list, for the legacy state `state` the host
/// would have made it in: the layouts the enhanced barriers' table gives as
/// the layout of that legacy state (COMMON, RENDER_TARGET,
/// UNORDERED_ACCESS). Other states (the shader read and copy states have
/// only internal "legacy" layouts) have none: such a texture is made as
/// before, without the list.
pub(crate) fn cast_layout(state: u32) -> Option<i32> {
    const COMMON: u32 = 0;
    const RENDER_TARGET: u32 = 0x4;
    const UNORDERED_ACCESS: u32 = 0x8;
    match state {
        COMMON => Some(D3D12_BARRIER_LAYOUT_COMMON.0),
        RENDER_TARGET => Some(D3D12_BARRIER_LAYOUT_RENDER_TARGET.0),
        UNORDERED_ACCESS => Some(D3D12_BARRIER_LAYOUT_UNORDERED_ACCESS.0),
        _ => None,
    }
}

/// Why an aliased view is copied although relaxed format casting is on
/// ([`cast_choice`], `crate::resource::uncast`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Uncast {
    /// The driver refused to make the written texture with the castable list.
    Refused = 1,
    /// The written texture was made without the list (its initial state has
    /// no layout of its own, [`cast_layout`]).
    Without = 2,
    /// A shader view of the texture in the view's format could not be made.
    View = 3,
    /// A draw or dispatch read the view while it wrote the texture: one
    /// texture cannot be in a read and a write state at once (the copy gave
    /// the read its own).
    ReadWritten = 4,
    /// A host library (the upscaler, frame generation) took the view: it
    /// makes its views in the texture's own format.
    Library = 5,
    /// Any other (another texture at the view's memory now).
    Other = 6,
}

impl Uncast {
    fn of(n: u8) -> Uncast {
        match n {
            1 => Uncast::Refused,
            2 => Uncast::Without,
            3 => Uncast::View,
            4 => Uncast::ReadWritten,
            5 => Uncast::Library,
            _ => Uncast::Other,
        }
    }
}

/// What an aliased view gets with relaxed format casting on: `pair`, whether
/// the two formats qualify ([`cast_pair`]); `made`, how the written texture
/// was made (`crate::resource::HostTexture::cast`); `uncast`, why the view
/// was taken off the cast before (0: it was not). `Ok`: a view of the
/// written texture; `Err(Some(why))`: the copy, counted; `Err(None)`: the
/// copy, not a view casting would serve.
pub(crate) fn cast_choice(pair: bool, made: u8, uncast: u8) -> Result<(), Option<Uncast>> {
    if !pair {
        return Err(None);
    }
    if uncast != 0 {
        return Err(Some(Uncast::of(uncast)));
    }
    match made {
        crate::resource::CAST_MADE => Ok(()),
        crate::resource::CAST_REFUSED => Err(Some(Uncast::Refused)),
        _ => Err(Some(Uncast::Without)),
    }
}

/// The shader view of `texture`, made with a castable list
/// ([`cast_list`]), for a view in another format of a texture the title
/// placed in its memory: `desc`, the title's view, kept if the texture was
/// made castable to its format (its levels and layers are the texture's: the
/// two have the same, `crate::resource::alias_of`); with none, a view of the
/// whole texture in `format`, of `dimension` (`D3D12_SRV_DIMENSION`
/// numbering). `None`: no such view can be made.
pub(crate) fn cast_srv(
    texture: &ID3D12Resource,
    desc: Option<D3D12_SHADER_RESOURCE_VIEW_DESC>,
    format: u32,
    dimension: Option<u32>,
) -> Option<D3D12_SHADER_RESOURCE_VIEW_DESC> {
    // SAFETY: a live resource.
    let own = unsafe { texture.GetDesc() };
    let list = cast_list(own.Format.0 as u32, own.Flags.0 as u32, own.SampleDesc.Count, false)?;
    match desc {
        Some(d) => list.contains(&(d.Format.0 as u32)).then_some(d),
        None if list.contains(&format) => whole_view(format, dimension?, own.MipLevels, own.DepthOrArraySize),
        None => None,
    }
}

/// A shader view of a whole texture of `levels` levels and `layers` layers
/// in `format`, of `dimension` (`D3D12_SRV_DIMENSION` numbering: 2D, 2D
/// array, 3D; `None` for any other).
fn whole_view(format: u32, dimension: u32, levels: u16, layers: u16) -> Option<D3D12_SHADER_RESOURCE_VIEW_DESC> {
    const TEXTURE2D: u32 = 4;
    const TEXTURE2D_ARRAY: u32 = 5;
    const TEXTURE3D: u32 = 8;
    let levels = u32::from(levels);
    let anonymous = match dimension {
        TEXTURE2D => D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2D: D3D12_TEX2D_SRV { MostDetailedMip: 0, MipLevels: levels, PlaneSlice: 0, ResourceMinLODClamp: 0.0 },
        },
        TEXTURE2D_ARRAY => D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2DArray: D3D12_TEX2D_ARRAY_SRV { MipLevels: levels, ArraySize: u32::from(layers), ..Default::default() },
        },
        TEXTURE3D => D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture3D: D3D12_TEX3D_SRV { MipLevels: levels, ..Default::default() },
        },
        _ => return None,
    };
    Some(D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT(format as i32),
        ViewDimension: D3D12_SRV_DIMENSION(dimension as i32),
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: anonymous,
    })
}

/// What the draw or dispatch being prepared on this thread does with
/// textures, for relaxed format casting ([`cast_draw`]): the list (its
/// address), the views served by a cast it reads (the written texture's
/// title resource, the view's), the title textures it writes (targets,
/// unordered access).
struct DrawUses {
    list: usize,
    reads: Vec<(usize, usize)>,
    writes: Vec<usize>,
}

impl DrawUses {
    /// From here on, a draw of list `list` (a new one: forgets the last).
    fn begin(&mut self, list: usize) {
        self.list = list;
        self.reads.clear();
        self.writes.clear();
    }

    /// A use in list `list`: one of another list's begins a draw of its own.
    fn of(&mut self, list: usize) {
        if self.list != list {
            self.begin(list);
        }
    }

    /// The draw reads view `placed` of `source` through the cast. False if it
    /// writes `source` too.
    fn read(&mut self, source: usize, placed: usize) -> bool {
        if self.writes.contains(&source) {
            return false;
        }
        if !self.reads.contains(&(source, placed)) {
            self.reads.push((source, placed));
        }
        true
    }

    /// The draw writes `resource`: the views of it it reads through the cast
    /// (taken out).
    fn write(&mut self, resource: usize) -> Vec<usize> {
        if !self.writes.contains(&resource) {
            self.writes.push(resource);
        }
        let mut read = Vec::new();
        self.reads.retain(|&(source, placed)| {
            let hit = source == resource;
            if hit {
                read.push(placed);
            }
            !hit
        });
        read
    }
}

thread_local! {
    static DRAW_USES: std::cell::RefCell<DrawUses> =
        const { std::cell::RefCell::new(DrawUses { list: 0, reads: Vec::new(), writes: Vec::new() }) };
}

/// A draw or dispatch of `list` is being prepared on this thread (its views,
/// then its targets): what the last one read and wrote is forgotten
/// ([`cast_written`]). Nothing without relaxed format casting.
pub(crate) fn cast_draw(list: &HostList) {
    if cast_on() {
        let at = std::ptr::from_ref(list) as usize;
        DRAW_USES.with_borrow_mut(|d| d.begin(at));
    }
}

/// The draw being prepared on `list` writes title texture `resource` (a
/// target, an unordered access view): a view of it the same draw reads
/// through a cast is taken off it ([`Uncast::ReadWritten`]), counted.
/// Nothing without relaxed format casting.
pub(crate) fn cast_written(list: &HostList, resource: This) {
    if !cast_on() || resource.is_null() {
        return;
    }
    let at = std::ptr::from_ref(list) as usize;
    let read = DRAW_USES.with_borrow_mut(|d| {
        d.of(at);
        d.write(resource as usize)
    });
    for placed in read {
        uncast(placed as This, Uncast::ReadWritten, true);
    }
}

/// `crate::resource::uncast`, counted by `why` if the view had a cast.
fn uncast(placed: This, why: Uncast, sticky: bool) {
    if crate::resource::uncast(placed, why as u8, sticky) {
        CAST_EVENTS[why as usize].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        static SAID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        if SAID.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 16 {
            tracing::info!(view = ?placed, ?why, "an aliased view taken off the cast: copied as before from here on (VICTORY_ALIAS_CAST)");
        }
    }
}

/// The shader view of a view served by a cast could not be made
/// ([`cast_srv`]): taken off the cast for good ([`Uncast::View`]).
pub(crate) fn cast_view_refused(resource: This) {
    uncast(resource, Uncast::View, true);
}

/// A host library (the upscaler, frame generation) takes title texture
/// `resource`: if it is a view served by a cast, it is taken off it for good
/// ([`Uncast::Library`]) and given a copy of its own: the library makes its
/// views in the texture's own format.
pub(crate) fn cast_library(resource: This) {
    if cast_on() && crate::resource::cast_shared(resource) {
        uncast(resource, Uncast::Library, true);
    }
}

/// [`alias`] by relaxed format casting: `Some(true)` if `placed`'s host copy
/// is `source`'s (nothing to copy, nothing to move: the reader's state is
/// asked for by the caller as for any texture); `None`: the copy, as before.
fn cast_served(list: &HostList, placed: This, source: This) -> Option<bool> {
    use crate::resource::CastNow;
    let mut now = crate::resource::cast_now(placed, source);
    if now == CastNow::Stale {
        // Another texture lies at the view's memory now: the view lets go of
        // the old one's copy and is looked at anew.
        uncast(placed, Uncast::Other, false);
        now = crate::resource::cast_now(placed, source);
    }
    if now != CastNow::Shared {
        return None;
    }
    let at = std::ptr::from_ref(list) as usize;
    let alone = DRAW_USES.with_borrow_mut(|d| {
        d.of(at);
        d.read(source as usize, placed as usize)
    });
    if !alone {
        // The draw writes the texture too: a copy of its own from here on.
        uncast(placed, Uncast::ReadWritten, true);
        return None;
    }
    ALIAS_CAST[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    Some(true)
}

/// Lets go of the buffers of [`alias`] no copy was recorded through for a
/// while (`crate::vram::trim_idle`); the next copy makes one again. 59 of
/// them held 257 MB of the card's memory in
/// play-20261128-164643-fast-softpages, one for each view ever read so.
pub(crate) fn trim_through() {
    use std::sync::atomic::Ordering::Relaxed;
    if !crate::vram::trim_idle() {
        return;
    }
    let gone: Vec<Arc<Through>> = {
        let mut map = THROUGH.lock().unwrap_or_else(|e| e.into_inner());
        let Some(map) = map.as_mut() else { return };
        // (Held by the table alone: no thread is recording a copy through it;
        // the lists that have hold its buffer.)
        let idle: Vec<usize> = map
            .iter()
            .filter(|(_, t)| Arc::strong_count(t) == 1 && crate::host::long_ago(t.used.load(Relaxed), crate::vram::TRIM_AFTER_MS, 60))
            .map(|(&placed, _)| placed)
            .collect();
        idle.iter().filter_map(|placed| map.remove(placed)).collect()
    };
    for through in gone {
        if through.buffer.is_some() {
            crate::vram::TRIMMED[0].fetch_add(through.bytes, Relaxed);
        }
        crate::host::retire(through);
    }
}

/// Brings `placed`, the texture of a view the title placed in the memory
/// of `source` in another format (`crate::resource::alias_of`), up to date
/// with what the host wrote to `source`: the texels of every level and
/// layer are copied as they are, from texture to texture where the host
/// copies between the two formats ([`direct_pair`], [`alias_direct`]), else
/// through a buffer. Recorded the first time
/// the list reads the view
/// and again whenever the list used `source` in another way since (wrote
/// it, or read it itself). Leaves `placed` in the copy destination state,
/// as [`upload`] does. False if the copy cannot be made: the caller fills
/// the texture from title memory, as before. With relaxed format casting
/// ([`cast_on`]) a view whose host copy is `source`'s own is served without
/// a copy (true, nothing recorded); see [`cast_served`].
pub(crate) fn alias(list: &HostList, placed: This, source: This) -> bool {
    const COPY_DEST: u32 = 0x400;
    const COPY_SOURCE: u32 = 0x800;
    // Relaxed format casting (`VICTORY_ALIAS_CAST`): the view is a view of
    // the written texture itself, nothing is copied.
    let casting = cast_on();
    if casting && let Some(served) = cast_served(list, placed, source) {
        return served;
    }
    // (All of its levels: the copy is level by level.)
    crate::resource::want_level(placed, 0);
    let (Some(to), Some(from)) = (
        crate::resource::host_resource(placed),
        crate::resource::host_resource(source),
    ) else {
        return false;
    };
    if casting && windows::core::Interface::as_raw(to) == windows::core::Interface::as_raw(from) {
        // One texture already (a cast): nothing to copy.
        return true;
    }
    if casting && crate::resource::cast_shared(placed) {
        // Another texture's, by a cast: never copied into.
        return false;
    }
    // Why it is copied all the same (counted with each copy below).
    let why = if casting { crate::resource::cast_why(placed, source) } else { 0 };
    let Some(host) = host() else { return false };
    let through = {
        let mut map = THROUGH.lock().unwrap_or_else(|e| e.into_inner());
        let map = map.get_or_insert_with(HashMap::new);
        match map.get(&(placed as usize)) {
            Some(through) => through.clone(),
            None => {
                // SAFETY: live textures.
                let (of_from, of_to) = unsafe { (from.GetDesc(), to.GetDesc()) };
                // Levels times layers (a volume's slices are one part).
                let count = |d: &D3D12_RESOURCE_DESC| {
                    let layers = if d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D {
                        1
                    } else {
                        u32::from(d.DepthOrArraySize)
                    };
                    u32::from(d.MipLevels) * layers
                };
                let parts = count(&of_from);
                if parts == 0 || parts > ALIAS_PARTS || parts != count(&of_to) {
                    return false;
                }
                let mut rows = [(); 2]
                    .map(|()| vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); parts as usize]);
                let mut bytes = [0u64; 2];
                // SAFETY: plain queries; the out pointers are ours and
                // hold `parts` layouts each.
                unsafe {
                    host.device.GetCopyableFootprints(
                        &of_from,
                        0,
                        parts,
                        0,
                        Some(rows[0].as_mut_ptr()),
                        None,
                        None,
                        Some(&mut bytes[0]),
                    );
                    host.device.GetCopyableFootprints(
                        &of_to,
                        0,
                        parts,
                        0,
                        Some(rows[1].as_mut_ptr()),
                        None,
                        None,
                        Some(&mut bytes[1]),
                    );
                }
                let alike = rows[0].iter().zip(&rows[1]).all(|(a, b)| {
                    let (fa, fb) = (a.Footprint, b.Footprint);
                    a.Offset == b.Offset
                        && (fa.Width, fa.Height, fa.Depth, fa.RowPitch)
                            == (fb.Width, fb.Height, fb.Depth, fb.RowPitch)
                });
                if bytes[0] == 0 || bytes[0] != bytes[1] || !alike {
                    return false;
                }
                // (No buffer for a pair the host copies from texture to
                // texture, [`alias_direct`].)
                let direct = alias_direct() && direct_pair(of_from.Format.0, of_to.Format.0);
                let buffer = if direct {
                    None
                } else {
                    let Some(buffer) = host.uav_buffer(bytes[0]) else {
                        return false;
                    };
                    crate::host::name(&buffer, || {
                        format!(
                            "alias copy {}x{} f{} to f{}",
                            of_from.Width, of_from.Height, of_from.Format.0, of_to.Format.0
                        )
                    });
                    Some(buffer)
                };
                tracing::info!(
                    view = ?placed,
                    texture = ?source,
                    width = of_from.Width,
                    height = of_from.Height,
                    parts,
                    written_as = of_from.Format.0,
                    read_as = of_to.Format.0,
                    direct,
                    "a view placed in the memory of a texture the host writes, in another format: read from that texture by a copy on the host"
                );
                let [of_written, of_read] = rows;
                let through = Arc::new(Through {
                    used: std::sync::atomic::AtomicU64::new(0),
                    bytes: bytes[0],
                    buffer,
                    parts: of_written.into_iter().zip(of_read).collect(),
                });
                map.insert(placed as usize, through.clone());
                through
            }
        }
    };
    through.used.store(crate::host::moment(), std::sync::atomic::Ordering::Relaxed);
    // An upload from title memory can have already used this view. Only
    // a copy from the same GPU source can satisfy this read.
    list.first_use(placed as usize);
    let new_source = list.alias_source_changed(to, from);
    // The source's first use in the list records nothing (its prelude
    // brings it to the state); a use in another way since the last copy
    // shows as a change of state.
    let _stamp = list.pass_ours(crate::host::passes::Ours::AliasCopies);
    let before = list.transition(source, COPY_SOURCE).map(|(texture, before)| {
        let state = crate::host::legal_state(texture, COPY_SOURCE);
        let barrier = crate::host::transition(
            texture,
            D3D12_RESOURCE_STATES(before as i32),
            D3D12_RESOURCE_STATES(state as i32),
        );
        // SAFETY: an open list and a live texture.
        unsafe { list.list.ResourceBarrier(&[barrier]) };
        before
    });
    if !new_source && before.is_none() {
        return true;
    }
    card_writes(list, placed, to, None);
    crate::list::ensure_state(list, placed, COPY_DEST);
    let part = |texture: &ID3D12Resource, index: usize| D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: a borrowed pointer the location never releases.
        pResource: unsafe { std::mem::transmute_copy(texture) },
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            SubresourceIndex: index as u32,
        },
    };
    #[cfg(feature = "diagnostics")]
    list.note_op(|| {
        format!("alias {} of {source:?} into {placed:?}", if through.buffer.is_some() { "copy" } else { "direct" })
    });
    let Some(buffer) = &through.buffer else {
        // From texture to texture ([`alias_direct`]).
        // SAFETY: an open list and live textures, the source in the copy
        // source state and the view's in the copy destination state; the two
        // have the same parts of the same sizes (checked when made).
        unsafe {
            for index in 0..through.parts.len() {
                list.list.CopyTextureRegion(&part(to, index), 0, 0, 0, &part(from, index), None);
            }
        }
        ALIAS_COPIES[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        ALIAS_COPIES[1].fetch_add(through.bytes, std::sync::atomic::Ordering::Relaxed);
        if why != 0 {
            ALIAS_CAST[usize::from(why)].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        return alias_copied(list, source, before);
    };
    let rows = |row: &D3D12_PLACED_SUBRESOURCE_FOOTPRINT| D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: as above.
        pResource: unsafe { std::mem::transmute_copy(buffer) },
        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            PlacedFootprint: *row,
        },
    };
    let (common, read, written) = (
        D3D12_RESOURCE_STATE_COMMON,
        D3D12_RESOURCE_STATE_COPY_SOURCE,
        D3D12_RESOURCE_STATE_COPY_DEST,
    );
    // SAFETY: an open list and live resources; the buffer is as big as
    // the footprints and rests in the common state between copies.
    unsafe {
        list.list
            .ResourceBarrier(&[crate::host::transition(buffer, common, written)]);
        for (index, (of_written, _)) in through.parts.iter().enumerate() {
            list.list
                .CopyTextureRegion(&rows(of_written), 0, 0, 0, &part(from, index), None);
        }
        list.list
            .ResourceBarrier(&[crate::host::transition(buffer, written, read)]);
        for (index, (_, of_read)) in through.parts.iter().enumerate() {
            list.list
                .CopyTextureRegion(&part(to, index), 0, 0, 0, &rows(of_read), None);
        }
        list.list
            .ResourceBarrier(&[crate::host::transition(buffer, read, common)]);
    }
    list.keep(buffer);
    ALIAS_COPIES[2].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    ALIAS_COPIES[3].fetch_add(through.bytes, std::sync::atomic::Ordering::Relaxed);
    if why != 0 {
        ALIAS_CAST[usize::from(why)].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    alias_copied(list, source, before)
}

/// The end of [`alias`], its copy recorded: `before`, the state the list had
/// `source` in.
fn alias_copied(list: &HostList, source: This, before: Option<u32>) -> bool {
    const TARGET_OR_UNORDERED: u32 = 0x4 | 0x8;
    // A draw that also writes the source (a view of it handled before
    // this one) needs it in that state again; the next read of the alias
    // then copies once more, as it must after a write.
    if let Some(before) = before
        && before & TARGET_OR_UNORDERED != 0
    {
        crate::list::ensure_state(list, source, before);
    }
    true
}

/// Whether a texture refresh that finds the runtime remapping title memory
/// goes on without waiting for it (`VICTORY_TEXTURE_NO_WAIT=1`; off by
/// default).
///
/// A texture whose memory is all mapped is read in place, under a lock
/// the runtime takes alone while it changes a mapping
/// (`crate::watch::title_memory_reading`), so that no page goes away under
/// the read. While the world streams in the runtime remaps all the time,
/// and each of the frame's 150-360 refreshes waited for it: runs 99-101
/// have 4, 15 and 16 frame lines with over 300 ms of "textures", up to
/// 3,708 ms, and on every one of them the wait for this lock is the whole
/// of it (1,345 of 1,381 ms; 3,630 of 3,708; the write-watch askings 3-12
/// ms, the texture's own lock 0).
///
/// With the switch the refresh asks for the lock without waiting. If the
/// runtime has it, the texture is read through the kernel instead, which
/// needs no lock: it fails if a page is not there, and then the texture is
/// left as it is and read at its next refresh, a frame later. A read
/// through the kernel costs about 0.6 ms a megabyte against 0.3 in place.
///
/// What changes for the picture: a texture that arrives while the runtime
/// is remapping may show a frame later. A staging buffer that holds nothing
/// yet is filled with what is there all the same ([`fill_unlocked`]): a list
/// has recorded the upload from it by then.
///
/// The overlay's menu turns it on and off while playing.
fn no_wait() -> bool {
    crate::live::TEXTURE_NO_WAIT.get()
}

/// Whether a refresh that does not wait ([`no_wait`]) and finds a page
/// missing fills a staging buffer that was never filled from the pages that
/// are there (`VICTORY_TEXTURE_FILL=0`: it was left as it was made).
///
/// Left for the next refresh, it was uploaded as it was: the upload is
/// recorded before the refresh, and a texture picked by index has no next
/// refresh (its staging buffer goes with the upload). A texture the title
/// holds only the smaller levels of is never all there, so whenever the
/// runtime was remapping at that moment, its levels became zeros on the
/// card, good ones too: of 16,135 textures a recorded frame's slots show,
/// 2,382 had zeros in the first level shown; 137 of that frame's 787 repeated
/// uploads put zeros over a filled level (run pic1-1; 68,700 refreshes left
/// in the 150 s of world of run play1).
fn fill_unlocked() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_FILL").is_none_or(|v| v != "0"))
}

/// Since the last frame-rate line, with [`no_wait`]: refreshes that read
/// through the kernel because title memory was being remapped, and those
/// left for the next refresh because a page was not there; staging buffers
/// filled from the pages there ([`fill_unlocked`]), and of them those that
/// got less than was mapped (their slots are looked at again).
pub(crate) static UNLOCKED: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// Since the last frame-rate line, of texture refreshes on every thread, in
/// microseconds: waiting for the texture's own lock (another thread is
/// refreshing the same texture), asking the write watch and the guards,
/// waiting for title memory to hold still (the lock the runtime takes
/// alone while it remaps, `crate::watch::title_memory_reading`), and the
/// refreshes in all.
///
/// While the world streams in, the frame line's "textures" is seconds a
/// frame in some runs and tenths in others for the same megabytes (2,566
/// ms for 110 MB in run 93, 314 ms for 132 MB in run 91; before these
/// counters, runs 81, 83, 85 and 94 each had lines of 1.5-2.9 s), and the
/// submitting thread is not running while it lasts (run 93: 240-310 ms of
/// its own time a frame beside 1,100-1,800 ms of "textures"): it waits.
/// These say for what.
pub(crate) static REFRESH_WAITS: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// `f`'s result, its time added to [`REFRESH_WAITS`]' place `slot`.
fn waited<T>(slot: usize, f: impl FnOnce() -> T) -> T {
    let started = std::time::Instant::now();
    let out = f();
    REFRESH_WAITS[slot].fetch_add(started.elapsed().as_micros() as u64, std::sync::atomic::Ordering::Relaxed);
    out
}

thread_local! {
    /// Room to read a texture's memory into: one buffer per submitting
    /// thread. Each texture kept its own, a second copy in memory of every
    /// write-watched or partly mapped texture ever sampled, for the run.
    static READ: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Calls `f` with `size` bytes of this thread's read buffer (their
/// contents are whatever the last texture left).
fn with_read<R>(size: usize, f: impl FnOnce(&mut [u8]) -> R) -> R {
    READ.with(|read| {
        let mut read = read.borrow_mut();
        if read.len() < size {
            read.resize(size, 0);
        }
        f(&mut read[..size])
    })
}

/// Whether a texture all of whose memory is mapped is read through the
/// kernel's copy instead of in place (`VICTORY_TEXTURE_COPY=1`; off by
/// default). Round 3 of the memory work read every such texture that way
/// to be safe from pages taken away under the read; it cost 0.6 ms per MB
/// against 0.3 in place (90-105 ms a frame while the world streams in, runs
/// 72 and 73, against 20-40), and both runs with it lost the graphics
/// device, for a reason not found. The read in place is safe now for
/// another reason (`crate::watch::title_memory_reading`); this switch is
/// left to tell whether the copy was what lost the device.
fn through_copy() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_COPY").is_some_and(|v| v == "1"))
}

/// Calls `f` with the `size` bytes of title memory at `memory`, read
/// through the kernel into this thread's read buffer; pages that are not
/// there read as zeros. The bytes are those a read in place would see.
fn with_title<R>(memory: *const u8, size: usize, f: impl FnOnce(&[u8]) -> R) -> R {
    with_read(size, |read| {
        crate::host::copy_mapped(read.as_mut_ptr(), memory, size, false);
        f(read)
    })
}

/// Staging buffers alive (also those only a list still holds) and their
/// bytes.
static STAGED: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// The bytes of staging buffers alive ([`crate::residency`]).
pub(crate) fn live_staging_bytes() -> u64 {
    STAGED[1].load(std::sync::atomic::Ordering::Relaxed)
}

impl Drop for Staging {
    fn drop(&mut self) {
        use std::sync::atomic::Ordering::Relaxed;
        STAGED[0].fetch_sub(1, Relaxed);
        STAGED[1].fetch_sub(self.bytes, Relaxed);
    }
}

/// For the memory line: staging buffers alive, their bytes, and how many
/// of them their texture still has (the others wait for a list's reset).
#[cfg(feature = "diagnostics")]
pub(crate) fn memory() -> [u64; 3] {
    use std::sync::atomic::Ordering::Relaxed;
    let kept = STAGING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map_or(0, |map| map.len() as u64);
    [STAGED[0].load(Relaxed), STAGED[1].load(Relaxed), kept]
}

/// Staging buffers let go as idle since the start, and their bytes.
static LET_GO: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// For the memory line: staging buffers let go as idle, and their bytes.
#[cfg(feature = "diagnostics")]
pub(crate) fn let_go() -> [u64; 2] {
    use std::sync::atomic::Ordering::Relaxed;
    [LET_GO[0].load(Relaxed), LET_GO[1].load(Relaxed)]
}

/// Lets go of the staging buffers no list recorded a use of for `IDLE_MS`
/// and `IDLE_FRAMES` frames and no list holds: a staging buffer is system memory the size of its
/// texture, kept so that an unchanged texture is not uploaded again, and
/// those of textures no longer sampled were kept for the run (2,246 of
/// them, 2.1 GB, at the end of run 24). The next list that samples such a
/// texture makes a staging buffer anew, detiles and uploads once more.
/// Called before a submission starts, by the thread that submits.
pub(crate) fn let_go_idle() {
    use std::sync::atomic::Ordering::Relaxed;
    const IDLE_FRAMES: u64 = 4;
    let mut map = STAGING.lock().unwrap_or_else(|e| e.into_inner());
    let Some(map) = map.as_mut() else {
        return;
    };
    if map.is_empty() {
        return;
    }
    let idle_ms = crate::host::ram_idle_ms(crate::host::available_ram());
    // A list that recorded an upload or a check holds the staging until it
    // is reset: one only the table holds is named by no list, recorded or
    // running.
    let (mut went, mut bytes) = (0u64, 0u64);
    map.retain(|_, s| {
        let keep = Arc::strong_count(s) > 1
            || !crate::host::long_ago(s.used.load(Relaxed), idle_ms, IDLE_FRAMES);
        if !keep {
            LET_GO[0].fetch_add(1, Relaxed);
            LET_GO[1].fetch_add(s.bytes, Relaxed);
            went += 1;
            bytes += s.bytes;
        }
        keep
    });
    if went > 0 {
        crate::host::trail(|| format!("sweep: {went} staging buffers of textures let go ({} KiB), held by no list", bytes >> 10));
    }
}

/// Textures the host GPU wrote by a copy or resolve: their contents are on
/// the host, not in title memory, which stays as it was. Asked on every
/// texture upload by all the list threads at once, told rarely: split by
/// resource over read-write locks, so threads reading different textures do
/// not take turns at one lock.
static HOST_WRITTEN: [std::sync::RwLock<Option<std::collections::HashSet<usize>>>; HOST_WRITTEN_SHARDS] =
    [const { std::sync::RwLock::new(None) }; HOST_WRITTEN_SHARDS];
const HOST_WRITTEN_SHARDS: usize = 64;

/// The part of [`HOST_WRITTEN`] that holds `resource` (a heap address).
fn host_written_shard(resource: usize) -> &'static std::sync::RwLock<Option<std::collections::HashSet<usize>>> {
    &HOST_WRITTEN[((resource >> 4) ^ (resource >> 12)) % HOST_WRITTEN_SHARDS]
}

/// Whether `resource` is in [`HOST_WRITTEN`].
fn in_host_written(resource: usize) -> bool {
    host_written_shard(resource)
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|set| set.contains(&resource))
}

/// A host copy or resolve writes `resource`.
pub(crate) fn host_written(resource: This) {
    let new = {
        let mut set = host_written_shard(resource as usize).write().unwrap_or_else(|e| e.into_inner());
        set.get_or_insert_with(Default::default).insert(resource as usize)
    };
    // Diagnostics (run 177): where its title memory is, for placed views
    // the title reads that memory through ([`placed_in_host_written`]).
    if new && let Some((at, desc)) = crate::resource::texture_memory(resource) {
        // SAFETY: 56 bytes in the description's layout.
        let words = unsafe { std::ptr::from_ref(&desc).cast::<[u32; 14]>().read_unaligned() };
        let bytes = crate::resource::placed_bytes(&words).unwrap_or(0);
        if !at.is_null() && bytes > 0 {
            HOST_WRITTEN_AT
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(at as u64, (bytes, words[4], words[6], words[7], words[8], resource as usize));
        }
    }
}

/// The title memory of textures the host copied into, by address: bytes
/// and description words 4, 6, 7 and 8 (width, height, layers and levels,
/// format).
static HOST_WRITTEN_AT: Mutex<std::collections::BTreeMap<u64, (u64, u32, u32, u32, u32, usize)>> =
    Mutex::new(std::collections::BTreeMap::new());

/// A texture the title placed at `address` (description words `desc`) was
/// made: says so once if it lies in the memory of a texture the host
/// copied into ([`host_written`]). Its own host copy is filled from title
/// memory, which the copy never reached: the copied texels are on the
/// card in the other texture, where no shader that reads this view finds
/// them.
pub(crate) fn placed_in_host_written(address: u64, desc: &[u32; 14]) {
    let hit = {
        let map = HOST_WRITTEN_AT.lock().unwrap_or_else(|e| e.into_inner());
        map.range(..=address)
            .next_back()
            .filter(|(at, d)| address < **at + d.0)
            .map(|(at, d)| (*at, *d))
    };
    if let Some((at, (bytes, width, height, layers_levels, format, _))) = hit {
        static SAID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        if SAID.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 200 {
            tracing::warn!(
                view_address = format_args!("{address:#x}"),
                view_offset = address - at,
                view_width = desc[4],
                view_height = desc[6],
                view_layers_levels = format_args!("{:#x}", desc[7]),
                view_format = desc[8],
                copied_address = format_args!("{at:#x}"),
                copied_bytes = bytes,
                copied_width = width,
                copied_height = height,
                copied_layers_levels = format_args!("{layers_levels:#x}"),
                copied_format = format,
                "HERO LEAD: a placed texture view lies in the memory of a texture the host copied into: it is filled from title memory, which the copy never reached"
            );
        }
    }
}

/// Whether the host GPU wrote `resource` by a copy or resolve
/// ([`host_written`]): its host copy cannot be made again from title
/// memory.
pub(crate) fn host_wrote(resource: usize) -> bool {
    in_host_written(resource)
}

/// The title released a resource.
pub(crate) fn forget(resource: usize) {
    let mut map = STAGING.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(map) = map.as_mut() {
        map.remove(&resource);
    }
    let mut set = host_written_shard(resource).write().unwrap_or_else(|e| e.into_inner());
    if let Some(set) = set.as_mut() {
        set.remove(&resource);
    }
    // Its memory may be given to other textures now (run 177: most of the
    // "HERO LEAD" lines were views in memory a released texture had held).
    HOST_WRITTEN_AT.lock().unwrap_or_else(|e| e.into_inner()).retain(|_, d| d.5 != resource);
    let mut through = THROUGH.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(through) = through.as_mut() {
        through.remove(&resource);
    }
}

/// Whether `resource`'s host copy takes its contents from title memory:
/// a texture the host GPU does not render to or write.
pub(crate) fn title_written(texture: &ID3D12Resource) -> bool {
    const TARGET_DEPTH_UNORDERED: i32 = 0x7;
    // SAFETY: a live resource.
    unsafe { texture.GetDesc() }.Flags.0 & TARGET_DEPTH_UNORDERED == 0
}

/// Registers, once per list, `resource`'s staging buffer so that at submission
/// time its memory is refreshed and, if changed (or never uploaded), copied
/// into its host texture on the list's prelude command list.
pub(crate) fn upload(list: &HostList, resource: This, _texture: &ID3D12Resource) {
    upload_from(list, resource, 0);
}

thread_local! {
    /// The thread records uploads for a draw that bakes from them.
    pub(crate) static BAKING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The thread records the upload of a texture picked by index, of which
    /// that many bytes were found mapped just now (`u64::MAX`: not asked).
    pub(crate) static PICKING: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

/// Whether a staging buffer made for one upload of a texture picked by index
/// is filled without asking the write watch and the guards
/// (`VICTORY_TEXTURE_ONCE=0`: with, as before). What they say is for the next
/// refresh, and there is none: the buffer goes with the upload. Asking guards
/// the texture's blocks (a change of protection, under the lock every other
/// refresh wants), and the title's next write there faults to open them.
fn once() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_ONCE").is_none_or(|v| v != "0"))
}

/// A 128-bit digest of `bytes`, to tell a texture's memory changed: four
/// lanes of folded multiplications over 64 bytes at a time. (Not a
/// cryptographic one, which took 0.27 ms a megabyte, four times the detiling
/// it was to spare; nobody makes up textures to collide.)
pub(crate) fn digest(bytes: &[u8]) -> Digest {
    const K: [u64; 8] = [
        0xa076_1d64_78bd_642f,
        0xe703_7ed1_a0b4_28db,
        0x8ebc_6af0_9c88_c6e3,
        0x5899_65cc_7537_4cc3,
        0x1d8e_4e27_c47d_124f,
        0xeb44_acca_b455_d165,
        0x9e37_79b9_7f4a_7c15,
        0xc2b2_ae3d_27d4_eb4f,
    ];
    let fold = |a: u64, b: u64| {
        let p = u128::from(a) * u128::from(b);
        p as u64 ^ (p >> 64) as u64
    };
    let word = |b: &[u8]| {
        let mut w = [0; 8];
        w[..b.len()].copy_from_slice(b);
        u64::from_le_bytes(w)
    };
    let mut lanes = [K[0], K[1], K[2], K[3]];
    let mut step = |block: &[u8; 64]| {
        for (i, lane) in lanes.iter_mut().enumerate() {
            let a = word(&block[16 * i..16 * i + 8]);
            let b = word(&block[16 * i + 8..16 * i + 16]);
            // (What went in is added again: a product with a factor of zero
            // forgets neither the lane nor the block.)
            *lane = fold(a ^ K[4 + i], b ^ *lane).wrapping_add(a.rotate_left(23) ^ lane.rotate_left(41)) ^ b;
        }
    };
    let mut blocks = bytes.chunks_exact(64);
    for block in &mut blocks {
        step(block.try_into().unwrap_or(&[0; 64]));
    }
    let rest = blocks.remainder();
    let mut last = [0u8; 64];
    last[..rest.len()].copy_from_slice(rest);
    step(&last);
    let len = bytes.len() as u64;
    let low = fold(lanes[0] ^ K[1], lanes[1] ^ len) ^ fold(lanes[2] ^ K[3], lanes[3] ^ K[5]);
    let high = fold(lanes[0].rotate_left(32) ^ K[6], lanes[2] ^ len) ^ fold(lanes[1].rotate_left(32) ^ K[7], lanes[3] ^ K[2]);
    Digest(u128::from(low) << 64 | u128::from(high))
}

/// See [`digest`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Digest(pub(crate) u128);

/// [`upload`] of the levels from `first` on, the ones a view shows: of a
/// texture the title placed there may be no memory of the larger ones, and
/// what lies there is another texture's. (After victory-amd 4436f8f1.)
pub(crate) fn upload_from(list: &HostList, resource: This, first: u32) {
    let first = if crate::resource::held_only() { first } else { 0 };
    let host_written = in_host_written(resource as usize);
    // shortcut: a texture the host copied into keeps the host's contents
    // even if the title later writes its memory too.
    if host_written {
        return;
    }
    // Once a list for each first level; not again for one that the list's
    // upload of larger ones held too.
    if !list.first_use(1 << 63 | (resource as usize) << 4 | first as usize & 15) {
        return;
    }
    if !list.first_use(resource as usize) && staged_from(resource) <= first {
        return;
    }
    let Some(copy) = crate::resource::host_copy(resource) else {
        return;
    };
    ahead::listed(&copy);
    let Some(staging) = staging(resource, &copy, first) else {
        return;
    };
    use std::sync::atomic::Ordering::Relaxed;
    let picking = PICKING.get();
    if picking.is_none() {
        // A draw samples it through a table: kept and checked from here on.
        staging.once.store(false, Relaxed);
    }
    staging.used.store(crate::host::moment(), Relaxed);
    // Levels on demand: a view of the texture now starts at another
    // level, or another texture now starts inside its span, with no byte
    // of its memory changed. The levels are judged anew: detiled again at
    // this list's submission, and uploaded by this list's prelude.
    if staging.on_demand && staging.judgement() != staging.judged() {
        staging.forget();
        staging.dirty.store(true, Relaxed);
    }
    // Levels on demand: the last upload left a held level without tiles
    // (the card had no room, or no heap could be had), and nothing else
    // would record an upload again until the title writes the texture: the
    // level stayed empty, the texture blurred or black. Asked again about
    // once a second, and only when the card has room; the staging buffer
    // still holds the level's bytes.
    if staging.on_demand {
        let since = staging.waiting.load(Relaxed);
        if since != 0 && crate::host::long_ago(since, 1000, 2) {
            if crate::resource::room_lately() {
                staging.waiting.store(0, Relaxed);
                staging.dirty.store(true, Relaxed);
                crate::tiles::STATS[10].fetch_add(1, Relaxed);
            } else {
                staging.waiting.store(crate::host::moment().max(1), Relaxed);
            }
        }
    }
    if no_wait() && fill_unlocked() {
        let there = match picking {
            Some(there) if there != u64::MAX => there,
            _ => mapped_bytes(staging.memory, staging.read),
        };
        staging.expected.store(there, Relaxed);
    }
    // At submission time, `staging.refresh()` runs first (in parallel via
    // `Batch::refresh_front` or `Batch::refresh_textures`), and only then does
    // `PreludeUpload::finish_refresh` decide whether the list's prelude must
    // record `CopyTextureRegion`. This guarantees zero frames of latency when
    // title memory changes (including 3-buffer Bink video rings) and eliminates
    // the race with `VICTORY_JOIN_PARTS` / `VICTORY_THIN`.
    let on_demand = if staging.on_demand { crate::resource::host_tiled(resource) } else { None };
    list.defer_texture(PreludeUpload {
        staging,
        copy,
        resource: resource as usize,
        on_demand,
    });
}

/// Pure claim helper for [`PreludeUpload::finish_refresh`]: returns
/// `Some(first_upload)` when the host texture has never been uploaded or the
/// staging buffer was detiled since the last upload, and `None` when the host
/// texture already holds the staging buffer's current contents.
fn claim_upload(
    uploaded: &std::sync::atomic::AtomicBool,
    dirty: &std::sync::atomic::AtomicBool,
) -> Option<bool> {
    use std::sync::atomic::Ordering::AcqRel;
    let was_uploaded = uploaded.swap(true, AcqRel);
    let was_dirty = dirty.swap(false, AcqRel);
    (!was_uploaded || was_dirty).then_some(!was_uploaded)
}

/// The store's levels of a host copy made whole from it: how many, and their
/// bytes ([`crate::resource::HostTexture::prefill`]).
pub(crate) type Prefill = (u32, Arc<Vec<u8>>);

/// A title texture deferred to submission time so `staging.refresh()` runs
/// before deciding whether `HostList::prelude` must record `CopyTextureRegion`.
#[derive(Clone)]
pub(crate) struct PreludeUpload {
    pub(crate) staging: Arc<Staging>,
    pub(crate) copy: Arc<crate::resource::HostTexture>,
    resource: usize,
    on_demand: Option<crate::resource::OnDemand>,
}

impl PreludeUpload {
    /// The title memory the texture is read from: address and bytes.
    pub(crate) fn memory(&self) -> (usize, usize) {
        self.staging.memory()
    }

    /// Called on the submitting thread after `self.staging.refresh()` has
    /// completed for this submission. Returns `Some(first_upload)` when the
    /// list's prelude must record `CopyTextureRegion` into `self.copy.texture`.
    pub(crate) fn finish_refresh(&self) -> Option<bool> {
        use std::sync::atomic::Ordering::Relaxed;
        let Some(first_upload) = claim_upload(&self.staging.uploaded, &self.staging.dirty) else {
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::TexSkipped, 1);
            return None;
        };
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::TexUploads, 1);
        // A host copy that took the place of one with fewer levels: the slots
        // that show that one are made again once this upload has run.
        if self.staging.first == self.staging.level0 && self.copy.grown.swap(false, Relaxed) {
            crate::descriptor::host::levels_changed_after(self.staging.memory as u64);
        }
        // Every level of it is uploaded now: no later staging buffer of it
        // takes any from the host copy it replaced (one this upload takes is
        // held by the staging buffer until the prelude).
        if self.staging.first == self.staging.level0 {
            *self.copy.before.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
        // Levels on demand (`crate::tiles`): after `refresh()` has detiled,
        // give the held levels their memory on the queue before the prelude
        // copies into them; otherwise record what the host copy now holds.
        if let Some(on_demand) = &self.on_demand {
            let waiting = on_demand.uploaded(
                self.staging.detiled.load(Relaxed),
                self.staging.memory as u64,
            );
            self.staging.waiting.store(
                if waiting { crate::host::moment().max(1) } else { 0 },
                Relaxed,
            );
            // A texture picked by index has no staging buffer after this
            // upload: its slots are made due again by the texture pass.
            if waiting {
                crate::descriptor::host::levels_waiting(self.staging.memory as u64);
            }
        } else {
            self.staging.note_held();
            // (Those begun, those the title made that wait in the queue, and
            // the one this upload goes with: never too early a number.)
            let after = crate::host::submissions().0 + crate::queue::queued() + 1;
            self.staging.note_filled(&self.copy, after);
        }
        Some(first_upload)
    }

    /// For a list's prelude that records this upload, after
    /// [`PreludeUpload::finish_refresh`]: the levels it copies on the card
    /// from the host copy this one replaced ([`Card`]), if the detiling left
    /// them to that copy and `free` says the prelude can read the old copy
    /// (it is not itself written there). The old copy must still hold what
    /// it held when the detiling looked: else, or if `free` says no, those
    /// levels are detiled from title memory now and come from the staging
    /// buffer with the others.
    pub(crate) fn card(&self, free: impl Fn(&crate::resource::HostTexture) -> bool) -> Option<CardCopy> {
        use std::sync::atomic::Ordering::Relaxed;
        let kept = {
            let mut card = self.staging.card.lock().unwrap_or_else(|e| e.into_inner());
            match std::mem::replace(&mut *card, Card::None) {
                Card::Kept(kept) => kept,
                other => {
                    *card = other;
                    return None;
                }
            }
        };
        let same = *kept.old.holds.lock().unwrap_or_else(|e| e.into_inner()) == Some((kept.from, kept.held));
        if same && free(&kept.old) {
            return Some(CardCopy { old: kept.old, from: kept.from });
        }
        KEEP[3].fetch_add(1, Relaxed);
        self.staging.fill_kept(&self.copy, kept.from, kept.prefix);
        None
    }

    /// A host copy made whole from the store (`crate::texstore`): its larger
    /// levels, taken (once) for the prelude that records this upload
    /// ([`PreludeUpload::record`]). Taken on the submitting thread, in list
    /// order, also when the prelude is recorded on the helper
    /// (`VICTORY_PRELUDE_HELPER`): a prelude with one is recorded there.
    pub(crate) fn take_prefill(&self) -> Option<Prefill> {
        self.copy.prefill.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    /// Records `CopyTextureRegion` (and `prefill`, [`PreludeUpload::take_prefill`])
    /// onto `cmd_list` (the prelude command list). `self.copy.texture` must
    /// already be in `D3D12_RESOURCE_STATE_COPY_DEST`; with `card`
    /// ([`PreludeUpload::card`]), the old copy in
    /// `D3D12_RESOURCE_STATE_COPY_SOURCE`, and the list holds it until it has
    /// run. `host_list` (the list the prelude goes with) holds the prefill's
    /// buffer: a prefill comes only with it (the helper records preludes
    /// without one, `None`).
    pub(crate) fn record(
        &self,
        prefill: Option<Prefill>,
        host_list: Option<&HostList>,
        cmd_list: &ID3D12GraphicsCommandList,
        card: Option<&CardCopy>,
    ) {
        use std::sync::atomic::Ordering::Relaxed;
        let texture = &self.copy.texture;
        let (mut on_card, mut uploaded) = (0u64, 0u64);
        // A host copy made whole from the store (`crate::texstore`): its larger
        // levels, once, before the ones from title memory.
        debug_assert!(prefill.is_none() || host_list.is_some(), "a prefill without its list");
        if let Some((levels, bytes)) = prefill
            && let Some(host_list) = host_list
            && prefill_levels(host_list, cmd_list, &self.copy, levels, &bytes)
        {
            crate::texlate::whole(self.resource);
        }
        // The staging buffer lives as long as `self.staging`, which the list's
        // deferred steps hold until the list is reset after GPU completion.
        for (i, footprint) in self.staging.footprints.iter().enumerate() {
            let to = D3D12_TEXTURE_COPY_LOCATION {
                // SAFETY: a borrowed pointer the location never releases.
                pResource: unsafe { std::mem::transmute_copy(texture) },
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    SubresourceIndex: self.staging.first - self.staging.level0 + i as u32,
                },
            };
            // (One layer: `card_offer`.)
            let (level, _) = self.staging.part(i);
            if let Some(card) = card.filter(|card| level >= card.from) {
                let from = D3D12_TEXTURE_COPY_LOCATION {
                    // SAFETY: as above; the list holds the old copy.
                    pResource: unsafe { std::mem::transmute_copy(&card.old.texture) },
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: level - card.old.base },
                };
                // SAFETY: an open prelude list; both textures are live, alike
                // in format and in the size of this level (`card_offer`).
                unsafe { cmd_list.CopyTextureRegion(&to, 0, 0, 0, &from, None) };
                on_card += 1;
                continue;
            }
            uploaded += 1;
            let from = D3D12_TEXTURE_COPY_LOCATION {
                // SAFETY: as above.
                pResource: unsafe { std::mem::transmute_copy(&self.staging.buffer) },
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: self.staging.base + footprint.Offset,
                        ..*footprint
                    },
                },
            };
            // SAFETY: an open prelude list; both locations name live resources.
            unsafe { cmd_list.CopyTextureRegion(&to, 0, 0, 0, &from, None) };
        }
        if on_card > 0 {
            KEEP[0].fetch_add(1, Relaxed);
            KEEP[1].fetch_add(on_card, Relaxed);
        }
        if self.staging.replacing.swap(false, Relaxed) {
            KEEP[2].fetch_add(uploaded, Relaxed);
        }
    }
}

/// Records copies of levels `0..levels` of `copy` (in the copy destination
/// state) from `bytes`, laid out as the host lays out those subresources;
/// its views show them from then on.
fn prefill_levels(
    host_list: &HostList,
    cmd_list: &ID3D12GraphicsCommandList,
    copy: &crate::resource::HostTexture,
    levels: u32,
    bytes: &[u8],
) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    let Some(host) = host() else {
        return false;
    };
    let texture = &copy.texture;
    // SAFETY: a live resource.
    let d = unsafe { texture.GetDesc() };
    if levels == 0 || levels > u32::from(d.MipLevels) || d.DepthOrArraySize != 1 {
        return false;
    }
    let mut footprints = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); levels as usize];
    let mut total = 0;
    // SAFETY: outputs for `levels` subresources.
    unsafe {
        host.device.GetCopyableFootprints(&d, 0, levels, 0, Some(footprints.as_mut_ptr()), None, None, Some(&mut total));
    }
    if total as usize > bytes.len() {
        return false;
    }
    let Some((buffer, data)) = host.upload_buffer(total) else {
        return false;
    };
    // SAFETY: the mapping holds `total` bytes.
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), data, total as usize) };
    host_list.keep(&buffer);
    for (i, footprint) in footprints.iter().enumerate() {
        let to = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: a borrowed pointer the location never releases.
            pResource: unsafe { std::mem::transmute_copy(texture) },
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: i as u32 },
        };
        let from = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: as above.
            pResource: unsafe { std::mem::transmute_copy(&buffer) },
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: *footprint },
        };
        // SAFETY: an open list; both locations name live resources.
        unsafe { cmd_list.CopyTextureRegion(&to, 0, 0, 0, &from, None) };
    }
    copy.prefilled.store(levels, Relaxed);
    crate::texstore::PREFILLED.fetch_add(1, Relaxed);
    true
}

/// Levels on demand: the levels a list claimed for its zeros
/// (`crate::tiles::Tiled::claim`), held by the list's submission-time
/// step. A list that is reset without having been submitted gives the
/// claim up, or the next list that writes those levels would send no zeros
/// and what its write does not cover would be what the tiles' last owner
/// left.
struct Claimed {
    on_demand: crate::resource::OnDemand,
    fresh: u32,
    ran: std::sync::atomic::AtomicBool,
}

impl Drop for Claimed {
    fn drop(&mut self) {
        if self.fresh != 0
            && !*self.ran.get_mut()
            && let Some(tiled) = self.on_demand.tiled()
        {
            tiled.unclaim(self.fresh);
        }
    }
}

/// Records copies of zeros into every subresource of `texture`, which is in
/// the copy destination state.
pub(crate) fn zeros(list: &HostList, host: &crate::host::Host, texture: &ID3D12Resource) {
    // SAFETY: a live resource.
    let d = unsafe { texture.GetDesc() };
    let layers = if d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D { 1 } else { u32::from(d.DepthOrArraySize) };
    let count = u32::from(d.MipLevels) * layers;
    let mut footprints = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); count as usize];
    let mut bytes = 0u64;
    // SAFETY: outputs for `count` subresources.
    unsafe {
        host.device
            .GetCopyableFootprints(&d, 0, count, 0, Some(footprints.as_mut_ptr()), None, None, Some(&mut bytes));
    }
    if bytes == 0 || bytes == u64::MAX {
        return;
    }
    let Some((buffer, data)) = list.upload(host, bytes) else {
        return;
    };
    // SAFETY: a mapped buffer of `bytes` bytes, just made.
    unsafe { std::ptr::write_bytes(data, 0, bytes as usize) };
    let _step = list.pass_ours(crate::host::passes::Ours::Textures);
    for (i, footprint) in footprints.iter().enumerate() {
        let to = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: a borrowed pointer the location never releases.
            pResource: unsafe { std::mem::transmute_copy(texture) },
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: i as u32 },
        };
        let from = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: as above; the list holds the buffer until it is reset.
            pResource: unsafe { std::mem::transmute_copy(&buffer) },
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: *footprint },
        };
        // SAFETY: an open list; both locations name live resources.
        unsafe { list.list.CopyTextureRegion(&to, 0, 0, 0, &from, None) };
    }
}

/// Levels on demand (`crate::tiles`): the card itself is about to write
/// title texture `resource` in `list` (a copy or a resolve into level
/// `level`, or into every level). If its host copy `texture` was made
/// without memory, the levels written get theirs when the list is
/// submitted, ahead of it on the queue; the ones that have none yet are
/// first written with zeros, here in the same list, so that what the
/// card's write does not cover is not what the tiles' last owner left.
/// To be called before the list is brought to the state of that write.
/// shortcut: two lists that write the same new level, submitted in the
/// other order than recorded, lose the first one's write under the zeros
/// of the other; so does an upload recorded and not yet submitted.
pub(crate) fn card_writes(list: &HostList, resource: This, texture: &ID3D12Resource, level: Option<u32>) {
    let Some(on_demand) = crate::resource::host_tiled(resource) else {
        return;
    };
    let Some(tiled) = on_demand.tiled() else {
        return;
    };
    let levels = match level {
        Some(level) => tiled.with_level(level),
        None => tiled.every_level(),
    };
    if levels == 0 {
        return;
    }
    let fresh = tiled.claim(levels);
    // Of them, the ones whose zeros could not be recorded.
    let mut unzeroed = if host().is_none() { fresh } else { 0 };
    if fresh != 0
        && let Some(host) = host()
    {
        const COPY_DEST: u32 = 0x400;
        crate::list::ensure_state(list, resource, COPY_DEST);
        // SAFETY: a live resource.
        let d = unsafe { texture.GetDesc() };
        for level in (0..u32::from(d.MipLevels).min(32)).filter(|&level| fresh & (1u32 << level) != 0) {
            let mut footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
            let mut bytes = 0u64;
            // SAFETY: outputs for one subresource.
            unsafe {
                host.device
                    .GetCopyableFootprints(&d, level, 1, 0, Some(&mut footprint), None, None, Some(&mut bytes));
            }
            let Some((buffer, data)) = list.upload(host, bytes) else {
                // (With the levels that share its tiles, if it is one of
                // the small ones.)
                unzeroed |= tiled.with_level(level);
                continue;
            };
            // SAFETY: a mapped buffer of `bytes` bytes, just made.
            unsafe { std::ptr::write_bytes(data, 0, bytes as usize) };
            let to = D3D12_TEXTURE_COPY_LOCATION {
                // SAFETY: a borrowed pointer the location never releases.
                pResource: unsafe { std::mem::transmute_copy(texture) },
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: level },
            };
            let from = D3D12_TEXTURE_COPY_LOCATION {
                // SAFETY: as above; the list holds the buffer until it is reset.
                pResource: unsafe { std::mem::transmute_copy(&buffer) },
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: footprint },
            };
            // SAFETY: an open list; both locations name live resources.
            unsafe { list.list.CopyTextureRegion(&to, 0, 0, 0, &from, None) };
        }
    }
    // A new level without its zeros gets no tiles from this list: the
    // card's write into it is lost (the level reads zeros, as before the
    // write), which is less wrong than a part write over what the tiles'
    // last owner left. The next list that writes it claims it again.
    unzeroed &= fresh;
    if unzeroed != 0 {
        tiled.unclaim(unzeroed);
    }
    let levels = levels & !unzeroed;
    if levels == 0 {
        return;
    }
    let memory = crate::resource::texture_memory(resource).map_or(0, |(memory, _)| memory as u64);
    let step = Claimed {
        on_demand,
        fresh: fresh & !unzeroed,
        ran: std::sync::atomic::AtomicBool::new(false),
    };
    list.defer_host(move || {
        step.ran.store(true, std::sync::atomic::Ordering::Relaxed);
        step.on_demand.card_wrote(levels, memory);
    });
}

impl Staging {
    /// Levels on demand: what says, beside the mapping, which levels of
    /// the texture are the title's now. First the lowest level a live view
    /// of the texture shows (0 without a view that says): the title's own
    /// word, a texture it holds from level 3 on is viewed from level 3.
    /// Then where the next texture placed in this one's span starts, in
    /// bytes from this one's start (`u64::MAX`: none does): for a texture
    /// viewed from level 0 although a neighbour sits where its large
    /// levels would be.
    fn judgement(&self) -> [u64; 2] {
        let start = self.memory as u64;
        let first = crate::descriptor::host::first_viewed(start).map_or(0, u64::from);
        let limit = crate::descriptor::host::next_start(start, start.saturating_add(self.layout.size))
            .map_or(u64::MAX, |at| at - start);
        [first, limit]
    }

    /// What [`Staging::judgement`] said at the last detiling.
    fn judged(&self) -> [u64; 2] {
        use std::sync::atomic::Ordering::Relaxed;
        [self.judged[0].load(Relaxed), self.judged[1].load(Relaxed)]
    }

    /// Levels on demand: the levels that are the title's now, a bit a
    /// level. A level is held if no view starts above it, its bytes end
    /// before the next texture starts, and all of them are mapped. The
    /// smallest levels share the texture's first block and are held
    /// together. (The console layout: that block first, then the other
    /// levels from the smallest up, level 0 last:
    /// `victory_formats::texture::Layout`.) A texture this cannot tell
    /// the levels of holds them all.
    fn held_levels(&self, [first, limit]: [u64; 2]) -> u32 {
        let mips = &self.layout.mips;
        if self.layout.slices != 1 || mips.is_empty() || mips.len() > 32 {
            return u32::MAX;
        }
        let tail = (self.layout.first_tail_mip as usize).min(mips.len());
        let there = |from: u64, to: u64| {
            to > from && to <= limit && committed(self.memory.wrapping_add(from as usize), (to - from) as usize)
        };
        let mut held = 0u32;
        for (level, m) in mips.iter().enumerate().take(tail) {
            let end = if level == 0 { self.layout.slice_size } else { mips[level - 1].offset };
            if level as u64 >= first && there(m.offset, end) {
                held |= 1 << level;
            }
        }
        if tail < mips.len() && there(0, self.layout.alignment.min(self.layout.slice_size)) {
            for level in tail..mips.len() {
                if level as u64 >= first {
                    held |= 1 << level;
                }
            }
        }
        held
    }

    /// Forgets what the staging buffer was last filled from: the next
    /// refresh detiles anew, whether the memory changed or not.
    fn forget(&self) {
        *self.last.lock().unwrap_or_else(|e| e.into_inner()) = Last::default();
    }

    /// The title memory the texture is read from: address and bytes.
    pub(crate) fn memory(&self) -> (usize, usize) {
        (self.memory as usize, self.read)
    }

    /// The title's level and the array slice of the staging buffer's part
    /// `i`.
    fn part(&self, i: usize) -> (u32, u32) {
        let mips = self.mips - self.first;
        (self.first + i as u32 % mips, i as u32 / mips)
    }

    /// The host copy `copy` holds, once submission `after` has run (0: it
    /// has), what the staging buffer was filled from
    /// (`crate::resource::there_now`).
    fn note_filled(&self, copy: &crate::resource::HostTexture, after: u64) {
        copy.filled_by(self.read_at.load(std::sync::atomic::Ordering::Relaxed), after);
    }

    /// The host copy holds what the staging buffer was filled from
    /// ([`unchanged`]).
    fn note_held(&self) {
        let hash = self.last.lock().unwrap_or_else(|e| e.into_inner()).hash;
        *self.holds.lock().unwrap_or_else(|e| e.into_inner()) = hash.map(|hash| (self.first, hash));
        let parts = self.parts.lock().unwrap_or_else(|e| e.into_inner()).clone();
        *self.levels.lock().unwrap_or_else(|e| e.into_inner()) = hash.map(|hash| (hash, parts));
    }

    /// Detiles the texture memory into the staging buffer if it changed
    /// since the last time (and is mapped at all).
    pub(crate) fn refresh(&self) {
        use std::sync::atomic::Ordering::Relaxed;
        let started = std::time::Instant::now();
        let _texture = crate::timeline::span("a texture's refresh");
        let read = self.refresh_now();
        #[cfg(feature = "diagnostics")]
        self.note_occlusion(read);
        let preparing = &crate::host::PREPARING;
        preparing[2].fetch_add(started.elapsed().as_micros() as u64, Relaxed);
        preparing[3].fetch_add(read as u64, Relaxed);
    }

    /// For the frame recording: what the image the title's occlusion test is
    /// drawn into by its CPU (128x72 floats) holds as it goes to the card.
    #[cfg(feature = "diagnostics")]
    fn note_occlusion(&self, read: usize) {
        let Some(f) = self.footprints.first() else { return };
        let at = f.Footprint;
        if !crate::flashrec::recording() || (at.Width, at.Height) != (128, 72) || !matches!(at.Format.0, 39 | 41) {
            return;
        }
        let (mut least, mut most, mut sum, mut zeros) = (f32::INFINITY, f32::NEG_INFINITY, 0.0f64, 0);
        for y in 0..72usize {
            // SAFETY: the level's rows in the mapped staging buffer.
            let row = unsafe { self.data.add(f.Offset as usize + y * at.RowPitch as usize).cast::<f32>() };
            for x in 0..128 {
                // SAFETY: as above; a float.
                let v = unsafe { row.add(x).read_volatile() };
                (least, most, sum) = (least.min(v), most.max(v), sum + f64::from(v));
                zeros += usize::from(v == 0.0);
            }
        }
        // As title memory is at this moment, before anything else is done.
        let mut now = vec![0u8; self.read];
        let there = crate::host::read_into(self.memory, &mut now);
        let same = {
            let last = self.last.lock().unwrap_or_else(|e| e.into_inner());
            there && last.hash == Some(digest(&now))
        };
        let dirty = self.dirty.load(std::sync::atomic::Ordering::Relaxed);
        crate::flashrec::goes(|| {
            format!(
                "occlusion {:#x} read {read} dirty {dirty} still the same {same}: least {least} most {most} mean {:.3} zeros {zeros}",
                self.memory as usize,
                sum / (128.0 * 72.0)
            )
        });
    }

    /// Returns the bytes of title memory read.
    fn refresh_now(&self) -> usize {
        let whole = std::time::Instant::now();
        let read = self.refresh_timed();
        REFRESH_WAITS[3].fetch_add(whole.elapsed().as_micros() as u64, std::sync::atomic::Ordering::Relaxed);
        read
    }

    fn refresh_timed(&self) -> usize {
        let size = self.read;
        let start = self.memory as usize;
        let mut last = waited(0, || self.last.lock().unwrap_or_else(|e| e.into_inner()));
        let last = &mut *last;
        self.began.store(crate::watch::next_asking(), std::sync::atomic::Ordering::Relaxed);
        crate::soft::read_coming(start, size);
        let alone = self.once.load(std::sync::atomic::Ordering::Relaxed);
        if alone && last.hash.is_some() {
            return 0;
        }
        if alone {
            // Filled once, asking nothing: the other views of the runtime's
            // table's pages in it (the title's pool) are guarded all the
            // same, so that a write through them makes it due again
            // (`crate::soft::guard_for_upload`).
            crate::soft::guard_for_upload(start, start + size);
        }
        if !alone && let Some((now, written)) = waited(1, || crate::watch::writes(start, start + size, false)) {
            if last.asked != 0 && written.iter().all(|&(_, w)| w <= last.asked) {
                return 0;
            }
            last.asked = now;
            // Read through the copy, which stands unmapped pages: memory of
            // big pools is too slow to ask page by page.
            with_read(size, |read| {
                crate::host::copy_mapped(read.as_mut_ptr(), self.memory, size, false);
                // A host copy of the later levels alone may be replaced by
                // one with more levels, which takes the levels both have
                // from it while title memory still holds what it was filled
                // from: told by this digest (its `holds`, [`card_offer`]).
                // Taken for every texture now (only for those of later
                // levels before): a slot that keeps this copy for a texture
                // moved elsewhere is told by it that the copy took other
                // bytes (`crate::descriptor::host`, `VICTORY_KEEP_MOVED`),
                // and one of before would say nothing changed. Only textures
                // whose memory was written come here.
                last.hash = Some(digest(read));
                self.detile(read);
            });
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::TexWatched, size as u64);
            return size;
        }
        // View memory has no write-watch, and a texture there was hashed
        // whole at every check: 229 MB and 51 ms a frame in a gameplay view
        // where two textures change (run 58). It is guarded now, as buffers
        // in view memory are: a write of the title's to it faults once and
        // is noted, a mapping is announced by the runtime. While neither
        // happened the texture is as it was. What the guard cannot see (a
        // write to the same pages through another view) is still found by
        // the hash, which is taken every eighth frame only, by the
        // texture's address, so the textures take turns.
        // `VICTORY_TEXTURE_GUARD=0` hashes at every check, as before.
        static GUARD: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        // The guard saw no write: a change the hash finds came another way.
        let mut blind = false;
        if !alone
            && *GUARD.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_GUARD").is_none_or(|v| v != "0"))
            && let Some((now, written)) = waited(1, || crate::watch::writes(start, start + size, true))
        {
            const HASH_EVERY: u64 = 8;
            let unwritten = last.asked != 0 && written.iter().all(|&(_, w)| w <= last.asked);
            last.asked = now;
            let frame = crate::frame::current();
            let turn = frame
                .wrapping_add((start >> 16) as u64)
                .is_multiple_of(HASH_EVERY);
            // A texture starts hot: one written that way from its first
            // frames on changes before the hash has ever caught it.
            if last.hot_until == 0 {
                last.hot_until = frame + HOT_FRAMES;
            }
            let hot = hot_textures() && frame < last.hot_until;
            if unwritten && !turn && !hot {
                return 0;
            }
            blind = unwritten;
        }
        // A change the guard did not see: hashed at every check for a while.
        let found_blind = |last: &mut Last| {
            if blind && hot_textures() {
                last.hot_until = crate::frame::current() + HOT_FRAMES;
                #[cfg(feature = "diagnostics")]
                crate::copystat::add(crate::copystat::C::TexHot, 1);
            }
        };
        // From here on the texture's memory may be read in place. Held until
        // that read is done: the runtime changes what title memory shows
        // only with this taken alone, so what `committed` finds mapped
        // stays mapped (see `crate::watch::title_memory_reading`; without
        // it a page went between the asking and the read in runs 71 and
        // 74).
        let _mapped = if no_wait() {
            // Not waited for: while the runtime remaps title memory the
            // texture is read through the kernel instead, whole or not at
            // all (`no_wait`).
            let Some(mapped) = crate::watch::title_memory_reading_now() else {
                return self.refresh_unlocked(last, size);
            };
            mapped
        } else {
            waited(2, crate::watch::title_memory_reading)
        };
        if !committed(self.memory, size) {
            // Partly mapped: a streamed texture with only some mips' pages
            // there, the usual state while it streams in. Read through the
            // copy, which stands unmapped pages (zeros), and upload what
            // is there; nothing at all mapped changes nothing.
            // shortcut: read again at most every 30 frames (reading around
            // unmapped pages is slow, and nothing tells us when pages
            // arrive): a mip that streams in shows up to 30 frames late.
            let frame = crate::frame::current();
            if last.partial.is_some_and(|at| frame < at + 30) {
                return 0;
            }
            last.partial = Some(frame);
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::TexHashed, size as u64);
            let changed = with_read(size, |read| {
                crate::host::copy_mapped(read.as_mut_ptr(), self.memory, size, false);
                let hash = digest(read);
                if last.hash == Some(hash) {
                    return false;
                }
                last.hash = Some(hash);
                if read.iter().all(|&b| b == 0) {
                    return false;
                }
                self.detile(read);
                self.read_at.store(0, std::sync::atomic::Ordering::Relaxed);
                true
            });
            #[cfg(feature = "diagnostics")]
            if changed {
                crate::copystat::add(crate::copystat::C::TexChanged, size as u64);
            }
            if changed {
                found_blind(last);
            }
            return size;
        }
        // (Pages the runtime shows through its table, `crate::soft`, are not
        // mapped: read through it, never in place, which would map them.)
        if through_copy() || crate::soft::any(start, start + size) {
            return with_title(self.memory, size, |tiled| {
                let hash = digest(tiled);
                #[cfg(feature = "diagnostics")]
                crate::copystat::add(crate::copystat::C::TexHashed, size as u64);
                if last.hash == Some(hash) {
                    return size;
                }
                last.hash = Some(hash);
                found_blind(last);
                self.detile(tiled);
                self.keep_whole(tiled);
                #[cfg(feature = "diagnostics")]
                crate::copystat::add(crate::copystat::C::TexChanged, size as u64);
                size
            });
        }
        // SAFETY: committed memory of the texture's layout size, and it
        // stays committed while `_mapped` is held.
        let tiled = unsafe { std::slice::from_raw_parts(self.memory, size) };
        let hash = digest(tiled);
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::TexHashed, size as u64);
        if last.hash == Some(hash) {
            return size;
        }
        last.hash = Some(hash);
        found_blind(last);
        self.detile(tiled);
        self.keep_whole(tiled);
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::TexChanged, size as u64);
        size
    }

    /// A refresh while the runtime is remapping title memory ([`no_wait`]):
    /// the texture is read through the kernel, which fails if a page of it
    /// is not there at this moment. Then a staging buffer that was filled
    /// before keeps what it holds and the texture is looked at again at its
    /// next refresh (what was learnt about writes to it is forgotten, so
    /// that it is not passed over as unwritten); one never filled takes the
    /// pages that are there ([`Staging::fill`]). Returns the bytes read.
    fn refresh_unlocked(&self, last: &mut Last, size: usize) -> usize {
        use std::sync::atomic::Ordering::Relaxed;
        let read = with_read(size, |read| {
            if !crate::host::read_into(self.memory, read) {
                return false;
            }
            let hash = digest(read);
            if last.hash != Some(hash) {
                last.hash = Some(hash);
                self.detile(read);
                self.keep_whole(read);
            }
            true
        });
        if read {
            UNLOCKED[0].fetch_add(1, Relaxed);
            size
        } else if last.hash.is_none() && fill_unlocked() {
            self.fill(last, size)
        } else {
            UNLOCKED[1].fetch_add(1, Relaxed);
            last.asked = 0;
            0
        }
    }

    /// The first filling of the staging buffer while the runtime is
    /// remapping title memory, of a texture not all of which can be read:
    /// with the pages that are there, zeros for the others, as a partly
    /// mapped texture is filled under the lock. Pages that are away only
    /// for the moment of a change (the runtime unmaps the rest of a view to
    /// change one page of it) are read when that change is over. If less
    /// was read than was mapped when the upload was recorded, or is mapped
    /// now, the texture's slots are looked at again.
    fn fill(&self, last: &mut Last, size: usize) -> usize {
        use std::sync::atomic::Ordering::Relaxed;
        let start = self.memory as u64;
        let mut there = 0;
        let got = with_read(size, |read| {
            let mut got = 0;
            for _ in 0..4 {
                got = crate::host::read_there(self.memory, read) as u64;
                there = mapped_bytes(self.memory, size);
                if got >= there.max(self.expected.load(Relaxed)) {
                    break;
                }
                crate::watch::change_over();
            }
            if got != 0 {
                last.hash = Some(digest(read));
                self.detile(read);
                self.read_at.store(0, Relaxed);
            }
            got
        });
        last.partial = Some(crate::frame::current());
        UNLOCKED[2].fetch_add(1, Relaxed);
        if got < there.max(self.expected.load(Relaxed)) {
            UNLOCKED[3].fetch_add(1, Relaxed);
            last.asked = 0;
            crate::descriptor::host::read_short(start);
        } else {
            crate::descriptor::host::read_all(start);
        }
        size
    }

    /// `tiled`, read whole, was detiled: a texture of all its levels from
    /// level 0 is given to the store (`crate::texstore`), detiled again
    /// into memory of ours (the staging buffer is the card's to read, slow
    /// for the processor).
    fn keep_whole(&self, tiled: &[u8]) {
        if !crate::texstore::on()
            || self.first != 0
            || self.level0 != 0
            || self.on_demand
            || self.layout.slices != 1
            || tiled.len() as u64 != self.layout.size
            || self.footprints.len() != self.mips as usize
        {
            return;
        }
        // (The detiling, digests and writing on the store's thread: here
        // only a copy of the memory, once per content.)
        let parts: Vec<(u64, u32, u32)> = self
            .footprints
            .iter()
            .zip(&self.rows)
            .map(|(f, &rows)| (f.Offset, f.Footprint.RowPitch, rows * f.Footprint.Depth))
            .collect();
        crate::texstore::keep(self.shape, &self.layout, tiled, parts);
    }

    /// Detiles `tiled` (the texture's memory) into the staging buffer.
    fn detile(&self, tiled: &[u8]) {
        *self.parts.lock().unwrap_or_else(|e| e.into_inner()) = level_digests(&self.layout, self.first, tiled);
        // (Read whole, unless the caller says otherwise after this.)
        let began = self.began.load(std::sync::atomic::Ordering::Relaxed);
        self.read_at.store(began, std::sync::atomic::Ordering::Relaxed);
        // Levels on demand: which levels are the title's is judged here,
        // once, for what the staging buffer holds from now on. The step
        // that gives levels their memory goes by this answer.
        let held = if self.on_demand {
            use std::sync::atomic::Ordering::Relaxed;
            let judged = self.judgement();
            self.judged[0].store(judged[0], Relaxed);
            self.judged[1].store(judged[1], Relaxed);
            let held = self.held_levels(judged);
            self.detiled.store(held, Relaxed);
            held
        } else {
            u32::MAX
        };
        // The levels from this one on are copied on the card from the host
        // copy this one's replaced ([`Staging::card`]).
        let kept = self.keep_from(tiled);
        #[cfg(feature = "diagnostics")]
        if tiled.iter().all(|&b| b == 0) {
            tracing::debug!(
                memory = ?self.memory,
                desc = ?self.layout.desc,
                "a sampled texture's memory is all zero (not streamed yet, or a failed BCPack read)"
            );
        }
        self.detile_levels(tiled, held, 0..kept);
        // Dirty once the image is all in the staging buffer, not before
        // (upstream `9c332a1`): a list's prelude on another thread that
        // claims the upload ([`claim_upload`]) meanwhile found it dirty and
        // copied a staging buffer half detiled, and this refresh's own
        // claim then found it clean.
        self.dirty.store(true, std::sync::atomic::Ordering::Release);
    }

    /// Detiles the levels `levels` of `tiled` (the title's level numbers)
    /// into the staging buffer; of them those not in `held` (a bit a level)
    /// are zeros.
    fn detile_levels(&self, tiled: &[u8], held: u32, levels: std::ops::Range<u32>) {
        for (i, (footprint, &rows)) in self.footprints.iter().zip(&self.rows).enumerate() {
            let (mip, slice) = self.part(i);
            if !levels.contains(&mip) {
                continue;
            }
            let f = footprint.Footprint;
            let pitch = f.RowPitch as usize;
            // The last row of the last subresource is not padded to its pitch
            // (VIctory 4fc9d70): to the end of the buffer at most, where a
            // block of the pool goes on with another texture's.
            let len = (pitch * rows as usize * f.Depth as usize)
                .min(self.bytes.saturating_sub(footprint.Offset) as usize);
            // SAFETY: the subresource's part of the mapped staging buffer.
            let linear = unsafe {
                std::slice::from_raw_parts_mut(self.data.add(footprint.Offset as usize), len)
            };
            if mip < 32 && held & (1 << mip) == 0 {
                // Not the title's: zeros, not what lies in that memory.
                linear.fill(0);
                continue;
            }
            if let Err(e) =
                self.layout
                    .detile(tiled, mip, slice, linear, pitch, pitch * rows as usize)
            {
                tracing::warn!(?e, mip, slice, "texture not detiled");
                return;
            }
        }
    }

    /// The first level (the title's number) that a detiling of `tiled` leaves
    /// to a copy on the card from the host copy this one's replaced
    /// ([`Card`]): the levels from the first one the old copy was last filled
    /// from, if what it was filled from is what `tiled` holds of them now (a
    /// digest of those bytes alike, and nothing filled the old copy again
    /// since it was offered). Asked at the first detiling alone: a later one
    /// is of bytes the title wrote since, and detiles every level.
    /// `u32::MAX`: none is left.
    fn keep_from(&self, tiled: &[u8]) -> u32 {
        use std::sync::atomic::Ordering::Relaxed;
        let mut card = self.card.lock().unwrap_or_else(|e| e.into_inner());
        match std::mem::replace(&mut *card, Card::None) {
            Card::Offered(kept) => {
                let same = tiled.len() >= kept.prefix
                    && digest(&tiled[..kept.prefix]) == kept.held
                    && *kept.old.holds.lock().unwrap_or_else(|e| e.into_inner()) == Some((kept.from, kept.held));
                if same {
                    let from = kept.from;
                    *card = Card::Kept(kept);
                    from
                } else {
                    KEEP[3].fetch_add(1, Relaxed);
                    u32::MAX
                }
            }
            Card::Kept(_) | Card::None => u32::MAX,
        }
    }

    /// The levels from `from` on, which the first detiling left to a copy on
    /// the card that is not made after all ([`PreludeUpload::card`]):
    /// detiled now from the first `prefix` bytes of title memory as they are
    /// (read through the kernel, pages not there as zeros). What the staging
    /// buffer was filled from is forgotten, so its next refresh detiles every
    /// level again, and its host copy is not taken to hold what title memory
    /// holds until an upload after that.
    fn fill_kept(&self, copy: &crate::resource::HostTexture, from: u32, prefix: usize) {
        let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        with_read(prefix, |read| {
            crate::host::read_there(self.memory, read);
            self.detile_levels(read, u32::MAX, from..u32::MAX);
        });
        *last = Last::default();
        drop(last);
        *copy.holds.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

/// Lets go of a title texture's staging buffer (lists that recorded an
/// upload from it hold it until they have run); the next upload makes one
/// anew.
pub(crate) fn unstage(resource: This) {
    let mut map = STAGING.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(map) = map.as_mut() {
        map.remove(&(resource as usize));
    }
}

/// Where a staged title texture's memory is: address and bytes.
pub(crate) fn staged_memory(resource: This) -> Option<(u64, u64)> {
    let map = STAGING.lock().unwrap_or_else(|e| e.into_inner());
    let (at, len) = map.as_ref()?.get(&(resource as usize))?.memory();
    Some((at as u64, len as u64))
}

/// A fingerprint of the title memory `[at, at + len)`, never 0: of all of
/// it up to 48 KiB, else of 16 KiB at its start, its middle and its end
/// (a texture streams in whole mips; the small ones lie first). Read
/// through the kernel, so pages not there count as zeros.
pub(crate) fn fingerprint(at: u64, len: u64) -> u64 {
    const WINDOW: usize = 16 << 10;
    thread_local! {
        static READ: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    let len = len as usize;
    let mut print = 0u128;
    READ.with(|read| {
        let mut read = read.borrow_mut();
        read.resize(3 * WINDOW, 0);
        let mut take = |from: usize, bytes: usize| {
            read[..bytes].fill(0);
            crate::host::copy_mapped(read.as_mut_ptr(), (at as usize + from) as *const u8, bytes, false);
            print = print.rotate_left(37) ^ digest(&read[..bytes]).0;
        };
        if len <= 3 * WINDOW {
            take(0, len);
        } else {
            take(0, WINDOW);
            take((len / 2) & !0xfff, WINDOW);
            take(len - WINDOW, WINDOW);
        }
    });
    let first = (print as u64 ^ (print >> 64) as u64).to_le_bytes();
    u64::from_le_bytes(first) | 1
}

/// Whether a title texture has a staging buffer: a list recorded its
/// upload, and the lists that sample it check it at submission.
/// For the frame listing: whether a list has uploaded `resource`'s staging
/// buffer, and whether it was detiled since. None: it has none.
#[cfg(feature = "diagnostics")]
pub(crate) fn staged_state(resource: This) -> Option<(bool, bool)> {
    use std::sync::atomic::Ordering::Relaxed;
    let map = STAGING.lock().unwrap_or_else(|e| e.into_inner());
    let staging = map.as_ref()?.get(&(resource as usize))?;
    Some((staging.uploaded.load(Relaxed), staging.dirty.load(Relaxed)))
}

/// The first level a title texture's staging buffer holds; `u32::MAX`
/// without one.
fn staged_from(resource: This) -> u32 {
    let map = STAGING.lock().unwrap_or_else(|e| e.into_inner());
    map.as_ref()
        .and_then(|map| map.get(&(resource as usize)))
        .map_or(u32::MAX, |s| s.first)
}

/// Whether the levels from `first` on of `resource`'s host copy were filled
/// from the bytes title memory holds now: an upload would bring nothing new.
/// (Of 787 repeated uploads of a frame that streams 398 were equal in every
/// byte, and a texture uploaded again costs a staging buffer, a detiling and
/// a copy more than this look.) `VICTORY_TEXTURE_SAME=0`: not asked.
pub(crate) fn unchanged(resource: This, first: u32) -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_SAME").is_none_or(|v| v != "0")) {
        return false;
    }
    let Some(copy) = crate::resource::made_copy(resource) else {
        return false;
    };
    let Some((from, held)) = *copy.holds.lock().unwrap_or_else(|e| e.into_inner()) else {
        return false;
    };
    let Some((memory, desc)) = crate::resource::texture_memory(resource) else {
        return false;
    };
    let Some(layout) = crate::resource::texture_layout(&desc) else {
        return false;
    };
    let layout = &layout.planes[0].layout;
    if from > crate::resource::read_from(layout, first).max(copy.base) {
        return false;
    }
    let size = layout.bytes_from(from) as usize;
    let asked = crate::watch::next_asking();
    let same = with_read(size, |read| {
        if crate::host::read_there(memory, read) == 0 {
            return false;
        }
        digest(read) == held
    });
    // (Its bytes are known as of now: `crate::resource::there_now`.)
    if same {
        copy.read_again(asked);
    }
    same
}

/// The digests of as many bytes of `tiled` (a texture's memory, of its levels
/// from `first` on) as the levels from each later one on take, the fewest
/// last; none for one that takes as many as the level before it.
pub(crate) fn level_digests(layout: &victory_formats::texture::Layout, first: u32, tiled: &[u8]) -> Vec<(usize, Digest)> {
    let mut out: Vec<(usize, Digest)> = Vec::new();
    let mut last = tiled.len();
    for level in first + 1..layout.mips.len() as u32 {
        let n = layout.bytes_from(level) as usize;
        if n > 0 && n < last {
            out.push((n, digest(&tiled[..n])));
            last = n;
        }
    }
    out
}

/// What title memory at another place holds against a texture's host copy
/// ([`holds_at`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HeldThere {
    /// The very bytes the copy was last filled from.
    Same,
    /// Other bytes.
    Other,
    /// Nothing of it could be read (not mapped, not shown by the runtime's
    /// table).
    Unreadable,
    /// Only zeros: nothing was put there yet.
    Zeros,
    /// What the copy was filled from is not known.
    Unknown,
}

/// Whether the texture `resource` describes, placed at `address` instead,
/// holds what its host copy was last filled from (its `holds`): the levels
/// from the one it was filled from on, read through the runtime's table
/// where that shows the pages (`crate::host::read_there`), and told by the
/// same digest. A texture the title moved: the old place may be unmapped
/// already (with soft pages its pages were remapped to the new place), and
/// the copy holds its bytes all the same.
///
/// Of the levels a view there shows, `first` the first of them: a title that
/// streams its textures moves one to a place with memory for its small levels
/// alone (the larger ones would be another texture's there), and a copy filled
/// when the larger ones were there was found to hold other bytes.
pub(crate) fn holds_at(resource: This, address: u64, first: u32) -> HeldThere {
    let Some(copy) = crate::resource::made_copy(resource) else {
        return HeldThere::Unknown;
    };
    let Some((from, held)) = *copy.holds.lock().unwrap_or_else(|e| e.into_inner()) else {
        return HeldThere::Unknown;
    };
    let Some((_, desc)) = crate::resource::texture_memory(resource) else {
        return HeldThere::Unknown;
    };
    let Some(layout) = crate::resource::texture_layout(&desc) else {
        return HeldThere::Unknown;
    };
    let layout = &layout.planes[0].layout;
    let size = layout.bytes_from(from) as usize;
    if size == 0 {
        return HeldThere::Unknown;
    }
    let shown = layout.bytes_from(crate::resource::read_from(layout, first)) as usize;
    let (size, held) = if shown < size && moved_levels() {
        let levels = copy.levels.lock().unwrap_or_else(|e| e.into_inner());
        match levels.as_ref().filter(|(of, _)| *of == held).and_then(|(_, parts)| parts.iter().find(|p| p.0 == shown)) {
            Some(&(n, held)) => (n, held),
            None => (size, held),
        }
    } else {
        (size, held)
    };
    let mut read = vec![0u8; size];
    held_there(crate::host::read_there(address as *const u8, &mut read), &read, held)
}

/// Whether a texture moved to a place with fewer of its levels is told by
/// those alone (`VICTORY_MOVED_LEVELS`, on; `0`: by all its copy was filled
/// with, as before; A/B-able).
fn moved_levels() -> bool {
    crate::toggled!("VICTORY_MOVED_LEVELS")
}

/// [`holds_at`] once `got` bytes of `read` were there.
fn held_there(got: usize, read: &[u8], held: Digest) -> HeldThere {
    if got == 0 {
        HeldThere::Unreadable
    } else if digest(read) == held {
        HeldThere::Same
    } else if read.iter().all(|&b| b == 0) {
        HeldThere::Zeros
    } else {
        HeldThere::Other
    }
}

#[cfg(test)]
#[test]
fn another_place_is_told_by_the_digest_of_what_the_copy_holds() {
    let texture: Vec<u8> = (0..4096u32).map(|i| (i % 253) as u8).collect();
    let held = digest(&texture);
    assert_eq!(held_there(texture.len(), &texture, held), HeldThere::Same);
    let mut other = texture.clone();
    other[4000] ^= 1;
    assert_eq!(held_there(other.len(), &other, held), HeldThere::Other);
    let zeros = vec![0u8; texture.len()];
    assert_eq!(held_there(zeros.len(), &zeros, held), HeldThere::Zeros);
    assert_eq!(held_there(0, &zeros, held), HeldThere::Unreadable);
}

/// Where the levels from `first` on of a title texture are: address and
/// bytes.
pub(crate) fn title_span(resource: This, first: u32) -> Option<(u64, u64)> {
    let (memory, desc) = crate::resource::texture_memory(resource)?;
    let layout = crate::resource::texture_layout(&desc)?;
    let layout = &layout.planes[0].layout;
    Some((memory as u64, layout.bytes_from(crate::resource::read_from(layout, first))))
}

pub(crate) fn is_staged(resource: This) -> bool {
    let map = STAGING.lock().unwrap_or_else(|e| e.into_inner());
    map.as_ref().is_some_and(|map| map.contains_key(&(resource as usize)))
}

/// The bytes of a title texture's memory, and whether all of it is mapped,
/// if the texture has been staged for upload.
/// (Whether it is mapped is asked only if `ask`; else it counts as mapped.)
pub(crate) fn staged(resource: This, ask: bool) -> Option<(u64, bool)> {
    let s = {
        let map = STAGING.lock().unwrap_or_else(|e| e.into_inner());
        map.as_ref()?.get(&(resource as usize))?.clone()
    };
    Some((s.read as u64, !ask || committed(s.memory, s.read)))
}

/// Whether `[at, at + len)` is committed memory (streamed textures may be
/// unmapped until their pages arrive).
pub(crate) fn committed(at: *const u8, len: usize) -> bool {
    // (What the title has unmapped and the system still shows is not there.)
    if crate::soft::leaving(at as usize, (at as usize).saturating_add(len)) {
        return false;
    }
    if by_query() {
        return committed_by_query(at, len);
    }
    if len == 0 {
        return true;
    }
    let (there, of) = readable(at as usize, len, true);
    there == of
}

/// Whether the two questions above and below are put to `VirtualQuery`, as
/// they were (`VICTORY_COMMITTED_QUERY=1`). `VirtualQuery` answers with the
/// length of the run of pages in the same state, which it finds by walking
/// the page tables to the run's end: 8.8 ms for one question in the title's
/// 1.1 GB block (round 6). The pass over the heap's views asks three or
/// more of them for every texture slot that is due, 3,000 slots a frame
/// when the card has no room (run 75): that pass then ran 208-264 ms, and
/// while it ran the submitting thread's write-watch askings waited behind
/// the walks (run 76: 8-22 askings a frame of 6-21 ms each, 46-172 ms).
fn by_query() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_COMMITTED_QUERY").is_some_and(|v| v == "1"))
}

/// Of the kernel's pages that hold `[at, at + len)` (`len > 0`): how many
/// can be read, and how many there are; with `all`, it stops at the first
/// that cannot. One question to the kernel for up to 256 pages at once
/// (`QueryWorkingSetEx`: the state of each page asked about, no walk); a
/// page not in the working set may still be there (never touched, or
/// trimmed), and a one-byte read through the kernel says.
/// A page that is committed and may not be read counts as not there, which
/// is what the callers ask for: they read or write the memory next.
fn readable(at: usize, len: usize, all: bool) -> (usize, usize) {
    use windows_sys::Win32::System::ProcessStatus::{K32QueryWorkingSetEx, PSAPI_WORKING_SET_EX_INFORMATION};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    const KERNEL_PAGE: usize = 4096;
    let (first, last) = (at / KERNEL_PAGE, at.saturating_add(len - 1) / KERNEL_PAGE);
    let of = last - first + 1;
    let mut there = 0;
    // SAFETY: plain data.
    let mut info: [PSAPI_WORKING_SET_EX_INFORMATION; 256] = unsafe { std::mem::zeroed() };
    let mut page = first;
    while page <= last {
        let n = (last - page + 1).min(info.len());
        for (i, entry) in info[..n].iter_mut().enumerate() {
            entry.VirtualAddress = ((page + i) * KERNEL_PAGE) as *mut _;
        }
        // SAFETY: `n` entries of the size given; our own process.
        let asked = unsafe {
            K32QueryWorkingSetEx(
                GetCurrentProcess(),
                info.as_mut_ptr().cast(),
                (n * size_of::<PSAPI_WORKING_SET_EX_INFORMATION>()) as u32,
            )
        } != 0;
        for (i, entry) in info[..n].iter().enumerate() {
            // Bit 0 of the answer: the page is in the working set.
            // SAFETY: plain data the query filled in.
            let valid = asked && unsafe { entry.VirtualAttributes.Flags } & 1 != 0;
            let mut byte = [0u8];
            if valid || crate::host::read_into(((page + i) * KERNEL_PAGE) as *const u8, &mut byte) {
                there += 1;
            } else if all {
                return (there, of);
            }
        }
        page += n;
    }
    (there, of)
}

fn committed_by_query(at: *const u8, len: usize) -> bool {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEMORY_BASIC_INFORMATION, VirtualQuery};
    let mut p = at as usize;
    let end = p + len;
    while p < end {
        // SAFETY: plain data filled in by the query.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a valid out pointer of the right size.
        let n = unsafe { VirtualQuery(p as *const _, &mut info, size_of_val(&info)) };
        if n == 0 || info.State != MEM_COMMIT {
            return false;
        }
        p = info.BaseAddress as usize + info.RegionSize;
    }
    true
}

/// How many bytes of `[at, at + len)` are committed memory: all of a
/// texture that is there, some of one streaming in (its smaller mips lie
/// at the start of its memory, and their pages are mapped first), none of
/// one not there. With neither the first nor the last page committed the
/// answer is none without a look at the pages between (two queries for the
/// slots whose texture is away, which are asked again and again).
pub(crate) fn mapped_bytes(at: *const u8, len: usize) -> u64 {
    if len == 0 {
        return 0;
    }
    let start = at as usize;
    // Streamed textures lie in views of physical pages, of which the runtime
    // knows which are there: one look, where the host was asked for every
    // 64 KiB of the texture (and once more for each that is not there).
    // `VICTORY_MAPPED_BY_VIEWS=0`: the host is asked, as before.
    static BY_VIEWS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *BY_VIEWS.get_or_init(|| std::env::var_os("VICTORY_MAPPED_BY_VIEWS").is_none_or(|v| v != "0"))
        && let Some(there) = crate::inplace::shown_bytes(start, len)
    {
        return there;
    }
    mapped_bytes_cached(start, len, || mapped_bytes_asked(at, len))
}

/// Answers of [`mapped_bytes_asked`] kept by this thread for the frame they
/// were asked in, while no change of mapping of ours began or ended since
/// (`VICTORY_MAPPED_CACHE`, on; `0`: asked every time, as before).
///
/// Each question asks the kernel about the texture's pages, and its working
/// set lock is what the page copier's unmappings wait for: the translating
/// threads asked 1.5 s of 26 s in the freezes of play-20261127-165235, for
/// the same textures again and again within a frame. An answer may be a
/// frame old; it is a measure of how much of a texture has arrived (the
/// upload reads through the kernel), not a promise. Asked every time on the
/// streaming path of 11:55 (`crate::soft::streaming_1155`), as then.
fn mapped_bytes_cached(start: usize, len: usize, ask: impl FnOnce() -> u64) -> u64 {
    type Kept = std::collections::HashMap<(usize, usize), (u64, u64, u64)>;
    thread_local! {
        static KEPT: std::cell::RefCell<Kept> = std::cell::RefCell::new(Kept::new());
    }
    if crate::soft::streaming_1155() || !crate::toggled!("VICTORY_MAPPED_CACHE") {
        return ask();
    }
    if let Some(frames) = mapped_shared() {
        return MAPPED_SHARED.answer(start, len, crate::frame::current(), frames, crate::watch::changes, ask);
    }
    let (frame, changes) = (crate::frame::current(), crate::watch::changes());
    // (While a change is under way, nothing is kept.)
    let steady = changes % 2 == 0;
    let found = KEPT.with(|kept| kept.borrow().get(&(start, len)).copied());
    if let Some((f, c, bytes)) = found
        && steady
        && f == frame
        && c == changes
    {
        MAPPED_CACHE[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        return bytes;
    }
    MAPPED_CACHE[1].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let bytes = ask();
    if steady && crate::watch::changes() == changes {
        KEPT.with(|kept| {
            let mut kept = kept.borrow_mut();
            if kept.len() >= 4096 {
                kept.retain(|_, v| v.0 == frame);
                if kept.len() >= 4096 {
                    kept.clear();
                }
            }
            kept.insert((start, len), (frame, changes, bytes));
        });
    }
    bytes
}

/// Since the start: [`mapped_bytes`] answered from what this thread kept,
/// and asked of the kernel.
pub(crate) static MAPPED_CACHE: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Round 28, `VICTORY_MAPPED_SHARED=1` (off by default): the answers of
/// [`mapped_bytes_cached`] kept in one table all threads share, across
/// frames, instead of per thread for the frame. An answer stays good while
/// no change of what title memory shows began or ended since it was asked
/// (`crate::watch::changes`, which the title's own mapping calls move too:
/// `victory-hle`'s `xmem` holds `title_memory_remapping` for them), and for
/// at most `VICTORY_MAPPED_SHARED_FRAMES` frames (8 by default; a bound for
/// what moves no count, if anything does). Ten translating threads asked the
/// kernel the same question every frame: 281 samples of
/// `NtQueryVirtualMemory`, 1.59 ms a frame, at 61 % hits per thread
/// (`D:\victory-runs\research\cpu-bottleneck-fable.md` 2.11). The counts of
/// [`MAPPED_CACHE`] count its answers as the thread's ones were.
///
/// `Some(frames)`: on, answers kept that many frames.
fn mapped_shared() -> Option<u64> {
    static ON: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = mapped_shared_of(
            std::env::var("VICTORY_MAPPED_SHARED").ok().as_deref(),
            std::env::var("VICTORY_MAPPED_SHARED_FRAMES").ok().as_deref(),
        );
        if let Some(frames) = on {
            tracing::info!(frames, "VICTORY_MAPPED_SHARED=1: textures' mapped bytes answered from one table of all threads, kept across frames while no mapping changed");
        }
        on
    })
}

/// [`mapped_shared`] of the two switches' values.
fn mapped_shared_of(on: Option<&str>, frames: Option<&str>) -> Option<u64> {
    (on.map(str::trim) == Some("1"))
        .then(|| frames.and_then(|f| f.trim().parse::<u64>().ok()).filter(|&f| f >= 1).unwrap_or(8))
}

static MAPPED_SHARED: MappedShared = MappedShared::new();

/// The shared table of [`mapped_shared`]: by range, the frame and the count
/// of changes it was asked at, and the answer; in shards by the range's
/// start, each a lock held only to look or to put.
struct MappedShared {
    shards: [std::sync::Mutex<Option<MappedKept>>; MappedShared::SHARDS],
}

type MappedKept = std::collections::HashMap<(usize, usize), (u64, u64, u64), std::hash::BuildHasherDefault<crate::host::AddressHash>>;

impl MappedShared {
    const SHARDS: usize = 64;
    /// Entries a shard keeps at most; beyond, those of older frames go.
    const ROOM: usize = 1024;

    const fn new() -> Self {
        MappedShared { shards: [const { std::sync::Mutex::new(None) }; MappedShared::SHARDS] }
    }

    fn shard(&self, start: usize) -> &std::sync::Mutex<Option<MappedKept>> {
        // (Textures lie on 64 KiB at least: the bits above those.)
        &self.shards[(start >> 16).wrapping_mul(0x9e37_79b9) % Self::SHARDS]
    }

    /// The answer for `[start, start + len)` at `frame`: kept, if asked at
    /// most `frames` frames ago with `changes()` as it is now and steady;
    /// else `ask`ed and kept if `changes()` stood meanwhile.
    fn answer(&self, start: usize, len: usize, frame: u64, frames: u64, changes: impl Fn() -> u64, ask: impl FnOnce() -> u64) -> u64 {
        let now = changes();
        // (While a change is under way, nothing is kept.)
        let steady = now % 2 == 0;
        let shard = self.shard(start);
        if steady {
            let found = shard.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|kept| kept.get(&(start, len)).copied());
            if let Some((f, c, bytes)) = found
                && c == now
                && frame >= f
                && frame - f < frames
            {
                MAPPED_CACHE[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                return bytes;
            }
        }
        MAPPED_CACHE[1].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let bytes = ask();
        if steady && changes() == now {
            let mut held = shard.lock().unwrap_or_else(|e| e.into_inner());
            let kept = held.get_or_insert_with(MappedKept::default);
            if kept.len() >= Self::ROOM {
                kept.retain(|_, v| v.1 == now && frame.saturating_sub(v.0) < frames);
                if kept.len() >= Self::ROOM {
                    kept.clear();
                }
            }
            kept.insert((start, len), (frame, now, bytes));
        }
        bytes
    }
}

#[cfg(test)]
mod mapped_shared_tests {
    use super::*;
    use std::cell::Cell;

    /// Round 28: an answer is kept across threads and frames while the
    /// count of changes stands, for at most the frames given; asked again
    /// when the count moved, and not kept while a change is under way or
    /// when one happened during the asking.
    #[test]
    fn answers_are_shared_while_no_mapping_changed() {
        let table = MappedShared::new();
        let asked = Cell::new(0u32);
        let ask = |bytes: u64| {
            asked.set(asked.get() + 1);
            bytes
        };
        let (start, len) = (0x7_0000_0000usize, 0x4_0000usize);
        assert_eq!(table.answer(start, len, 10, 8, || 4, || ask(100)), 100);
        // Another thread, later frames: kept.
        let other = std::thread::scope(|s| s.spawn(|| table.answer(start, len, 17, 8, || 4, || 999)).join().unwrap());
        assert_eq!(other, 100);
        assert_eq!(asked.get(), 1);
        // Eight frames on: asked again.
        assert_eq!(table.answer(start, len, 18, 8, || 4, || ask(200)), 200);
        assert_eq!(asked.get(), 2);
        // A mapping changed: asked again.
        assert_eq!(table.answer(start, len, 18, 8, || 6, || ask(300)), 300);
        assert_eq!(table.answer(start, len, 18, 8, || 6, || ask(301)), 300);
        assert_eq!(asked.get(), 3);
        // A change under way: asked, and not kept.
        assert_eq!(table.answer(start, len, 18, 8, || 7, || ask(400)), 400);
        assert_eq!(table.answer(start, len, 18, 8, || 8, || ask(500)), 500);
        assert_eq!(asked.get(), 5);
        // A change during the asking: not kept.
        let count = Cell::new(10u64);
        let moving = || {
            let c = count.get();
            count.set(c + 2);
            c
        };
        assert_eq!(table.answer(start + 0x10_0000, len, 18, 8, moving, || ask(600)), 600);
        assert_eq!(table.answer(start + 0x10_0000, len, 18, 8, || 14, || ask(700)), 700);
        assert_eq!(asked.get(), 7);
        // Another length of the same start is another question.
        assert_eq!(table.answer(start, len * 2, 18, 8, || 8, || ask(800)), 800);
    }

    #[test]
    fn the_shared_table_is_off_unless_one() {
        assert_eq!(mapped_shared_of(None, None), None);
        assert_eq!(mapped_shared_of(Some("0"), Some("4")), None);
        assert_eq!(mapped_shared_of(Some("1"), None), Some(8));
        assert_eq!(mapped_shared_of(Some("1"), Some("4")), Some(4));
        assert_eq!(mapped_shared_of(Some("1"), Some("0")), Some(8));
        assert_eq!(mapped_shared_of(Some("1"), Some("x")), Some(8));
    }
}

/// [`mapped_bytes`] asked of the kernel.
fn mapped_bytes_asked(at: *const u8, len: usize) -> u64 {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEMORY_BASIC_INFORMATION, VirtualQuery};
    let start = at as usize;
    let end = start.saturating_add(len);
    if !committed(at, 1) && !committed((end - 1) as *const u8, 1) {
        return 0;
    }
    if !by_query() {
        static BY_PAGE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if *BY_PAGE.get_or_init(|| std::env::var_os("VICTORY_MAPPED_BY_PAGE").is_some_and(|v| v == "1")) {
            // By page, without the walk: whole pages, cut to the range.
            let (there, _) = readable(start, len, false);
            return (there as u64 * 4096).min(len as u64);
        }
        // By 64 KiB block, one page asked of each: the title's memory is
        // mapped in blocks of that size (the console's page), and the
        // answer is a measure of how much of a texture has arrived, not a
        // promise that every byte can be read (the upload reads through the
        // kernel). By page, a texture half there cost a failed kernel read
        // for each of its missing pages, every frame it stayed due: 1,663
        // textures "uploaded in part" kept the pass over the heap's views at
        // 90-160 ms a frame (run 81). `VICTORY_MAPPED_BY_PAGE=1`: by page.
        const BLOCK: usize = 64 << 10;
        let mut there = 0u64;
        let mut block = start & !(BLOCK - 1);
        while block < end {
            let (lo, hi) = (block.max(start), block.saturating_add(BLOCK).min(end));
            if committed(lo as *const u8, 1) {
                there += (hi - lo) as u64;
            }
            block = block.saturating_add(BLOCK);
        }
        return there;
    }
    let (mut p, mut there) = (start, 0u64);
    while p < end {
        // SAFETY: plain data filled in by the query.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a valid out pointer of the right size.
        let n = unsafe { VirtualQuery(p as *const _, &mut info, size_of_val(&info)) };
        let next = (info.BaseAddress as usize).saturating_add(info.RegionSize).min(end);
        if n == 0 || next <= p {
            break;
        }
        if info.State == MEM_COMMIT {
            there += (next - p) as u64;
        }
        p = next;
    }
    there
}

/// The staging state of a title texture, made on first use.
fn staging(resource: This, copy: &crate::resource::HostTexture, first: u32) -> Option<Arc<Staging>> {
    let texture = &copy.texture;
    // Asked before the table is locked: the sweep lets go of a staging
    // buffer with its texture's host side locked, in that order.
    let on_demand = crate::resource::host_tiled(resource).is_some();
    let mut map = STAGING.lock().unwrap_or_else(|e| e.into_inner());
    let map = map.get_or_insert_with(HashMap::new);
    if let Some(s) = map.get(&(resource as usize))
        && s.first <= first.max(copy.base)
        && s.serial == copy.serial
    {
        return Some(s.clone());
    }
    let (memory, desc) = crate::resource::texture_memory(resource)?;
    let Some(layout) = crate::resource::texture_layout(&desc).map(|t| t.planes[0].layout.clone())
    else {
        once!(
            ?desc,
            "texture contents without a console layout not uploaded"
        );
        return None;
    };
    if layout.desc.swizzle.xor() {
        once!(?desc, "texture contents in an XOR mode not uploaded");
        return None;
    }
    let host = host()?;
    // SAFETY: a live resource.
    let d = unsafe { texture.GetDesc() };
    let level0 = copy.base;
    let mips = level0 + u32::from(d.MipLevels);
    let first = crate::resource::read_from(&layout, first).max(level0).min(mips - 1);
    let read = layout.bytes_from(first) as usize;
    let count = if d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D {
        mips - first
    } else {
        (mips - first) * u32::from(d.DepthOrArraySize)
    };
    let mut footprints = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); count as usize];
    let mut rows = vec![0u32; count as usize];
    let mut total = 0;
    // SAFETY: outputs for `count` subresources.
    unsafe {
        host.device.GetCopyableFootprints(
            &d,
            first - level0,
            count,
            0,
            Some(footprints.as_mut_ptr()),
            Some(rows.as_mut_ptr()),
            None,
            Some(&mut total),
        );
    }
    let (piece, buffer, base, data) = match crate::pool::staging(host, total) {
        Some((piece, buffer, base, data)) => (Some(piece), buffer, base, data),
        None => {
            // (`VICTORY_RESIDENCY=1`: no buffer of its own for a texture
            // picked by index while commit is short; it stays due.)
            let speculative = PICKING.get().is_some() && !BAKING.get();
            if crate::residency::upload_refused()
                || (speculative && !crate::residency::allow_staging_growth(false))
            {
                crate::residency::note_staging_deferred();
                return None;
            }
            let (buffer, data) = host.upload_buffer(total)?;
            crate::host::name(&buffer, || {
                format!(
                    "staging of {resource:?} {}x{}x{} f{}",
                    d.Width, d.Height, d.DepthOrArraySize, d.Format.0
                )
            });
            (None, buffer, 0, data)
        }
    };
    tracing::debug!(?desc, total, "texture contents uploaded from title memory");
    let replacing = copy.before.lock().unwrap_or_else(|e| e.into_inner()).is_some();
    let card = match card_offer(copy, &layout, &d, level0, mips, first, read, on_demand) {
        Some(offer) => Card::Offered(offer),
        None => Card::None,
    };
    STAGED[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    STAGED[1].fetch_add(total, std::sync::atomic::Ordering::Relaxed);
    let s = Arc::new(Staging {
        buffer,
        base,
        _piece: piece,
        data,
        footprints,
        rows,
        layout,
        mips,
        first,
        level0,
        read,
        serial: copy.serial,
        holds: copy.holds.clone(),
        levels: copy.levels.clone(),
        parts: Mutex::default(),
        once: std::sync::atomic::AtomicBool::new(once() && !on_demand && PICKING.get().is_some()),
        bytes: total,
        shape: desc.shape(),
        memory,
        last: Mutex::default(),
        dirty: std::sync::atomic::AtomicBool::new(true),
        uploaded: std::sync::atomic::AtomicBool::new(false),
        used: std::sync::atomic::AtomicU64::new(crate::host::moment()),
        expected: std::sync::atomic::AtomicU64::new(0),
        on_demand,
        detiled: std::sync::atomic::AtomicU32::new(0),
        judged: [const { std::sync::atomic::AtomicU64::new(0) }; 2],
        waiting: std::sync::atomic::AtomicU64::new(0),
        card: Mutex::new(card),
        replacing: std::sync::atomic::AtomicBool::new(replacing),
        began: std::sync::atomic::AtomicU64::new(0),
        read_at: std::sync::atomic::AtomicU64::new(0),
    });
    map.insert(resource as usize, s.clone());
    Some(s)
}

#[cfg(test)]
mod alias_direct_tests {
    use super::direct_pair;

    /// Only R32_UINT or R32_SINT written and R9G9B9E5 read go from texture
    /// to texture; every other pair goes through a buffer.
    #[test]
    fn only_the_32_bit_integer_to_shared_exponent_pair_is_direct() {
        // R32_UINT and R32_SINT into R9G9B9E5_SHAREDEXP.
        assert!(direct_pair(42, 67));
        assert!(direct_pair(43, 67));
        // Not the other way, not the same format, not R32_FLOAT (41) or
        // R32_TYPELESS (39), not into another format.
        assert!(!direct_pair(67, 42));
        assert!(!direct_pair(42, 42));
        assert!(!direct_pair(41, 67));
        assert!(!direct_pair(39, 67));
        assert!(!direct_pair(42, 28));
        assert!(!direct_pair(42, 41));
    }
}

#[cfg(test)]
mod title_memory_tests {
    use super::with_title;

    /// Title memory whose tail is reserved and not committed reads through
    /// the copy as its bytes and then zeros, without a fault; so does
    /// memory a page of which is taken away between two reads, and the
    /// zeros are zeros whatever the read buffer held before.
    #[test]
    fn an_uncommitted_tail_reads_as_zeros() {
        use windows_sys::Win32::System::Memory::*;
        const HEAD: usize = 0xb_0000;
        const SIZE: usize = 0x20_0000;
        // SAFETY: a private reservation of our own; only committed pages
        // are written in place, and nothing else reads them in place.
        unsafe {
            // The read buffer holds something else first.
            let other = vec![0x77u8; SIZE];
            with_title(other.as_ptr(), SIZE, |bytes| assert!(bytes.iter().all(|&b| b == 0x77)));
            let base = VirtualAlloc(std::ptr::null(), SIZE, MEM_RESERVE, PAGE_NOACCESS).cast::<u8>();
            assert!(!base.is_null());
            assert_eq!(VirtualAlloc(base.cast(), HEAD, MEM_COMMIT, PAGE_READWRITE), base.cast());
            base.write_bytes(0x5a, HEAD);
            with_title(base, SIZE, |bytes| {
                assert!(bytes[..HEAD].iter().all(|&b| b == 0x5a), "what is mapped");
                assert!(bytes[HEAD..].iter().all(|&b| b == 0), "what is not: zeros");
            });
            // The title takes a page in the middle away: zeros from then
            // on, the rest as before.
            assert_ne!(VirtualFree(base.add(0x4_0000).cast(), 0x1_0000, MEM_DECOMMIT), 0);
            with_title(base, SIZE, |bytes| {
                assert!(bytes[..0x4_0000].iter().all(|&b| b == 0x5a));
                assert!(bytes[0x4_0000..0x5_0000].iter().all(|&b| b == 0));
                assert!(bytes[0x5_0000..HEAD].iter().all(|&b| b == 0x5a));
                assert!(bytes[HEAD..].iter().all(|&b| b == 0));
            });
            assert_ne!(VirtualFree(base.cast(), 0, MEM_RELEASE), 0);
        }
    }

    /// The texture both device-loss runs named last (16 texels wide, 4 or 8
    /// high, format 10, layout 0x100, console flags 0x300000; its memory
    /// began 0x300 into a page in run 73 and 0x700 in run 72, and here also
    /// 0xf00, so that a page line runs through it): what the detiling is
    /// given and what it writes are the same read in place and read through
    /// the copy, and the rows it writes end where the staging buffer the
    /// host sizes for it ends (896 bytes for 4 rows of 128 bytes 256 apart,
    /// 1,920 for 8).
    #[test]
    fn the_small_texture_of_runs_72_and_73_detiles_the_same_both_ways() {
        use windows_sys::Win32::System::Memory::*;
        for (height, within) in [(4u32, 0x300usize), (8, 0x700), (4, 0xf00), (8, 0xf00)] {
            // The description as the log printed it, word for word.
            let words: [u32; 14] = [3, 0, 0, 0, 16, 0, height, 65537, 10, 1, 0, 256, 3_145_728, 0];
            // SAFETY: fourteen words are a resource description (56 bytes,
            // plain numbers).
            let desc: crate::resource::ResourceDesc = unsafe { std::mem::transmute(words) };
            let layout = crate::resource::texture_layout(&desc)
                .expect("a console layout")
                .planes[0]
                .layout
                .clone();
            let size = layout.size as usize;
            let (row, pitch) = (16 * 8, 256usize);
            assert!(size >= row * height as usize, "the layout holds every texel");
            // Committed pages and a reserved one after them; the texture
            // begins `within` bytes into the first, as the title placed it.
            // SAFETY: our own reservation; the committed part is written
            // and read in place, by this thread alone.
            unsafe {
                let pages = size.div_ceil(4096) + 1;
                let base = VirtualAlloc(std::ptr::null(), (pages + 1) * 4096, MEM_RESERVE, PAGE_NOACCESS).cast::<u8>();
                assert!(!base.is_null());
                assert_eq!(VirtualAlloc(base.cast(), pages * 4096, MEM_COMMIT, PAGE_READWRITE), base.cast());
                for i in 0..pages * 4096 {
                    base.add(i).write((i * 7 + i / 251) as u8);
                }
                let memory = base.add(within);
                let in_place = std::slice::from_raw_parts(memory, size);
                // The bytes: the same in place and through the copy.
                with_title(memory, size, |copied| assert_eq!(copied, in_place));
                // What the detiling writes: the same, and inside the bytes
                // the host's staging buffer for this texture has.
                let staged = (height as usize - 1) * pitch + row;
                assert_eq!(staged, if height == 4 { 896 } else { 1920 });
                let detile = |tiled: &[u8]| {
                    // The slice `Staging::detile` hands over: whole rows.
                    let mut linear = vec![0xeeu8; pitch * height as usize];
                    layout
                        .detile(tiled, 0, 0, &mut linear, pitch, pitch * height as usize)
                        .expect("detiled");
                    linear
                };
                let direct = detile(in_place);
                let through = with_title(memory, size, |copied| detile(copied));
                assert_eq!(direct, through);
                for y in 0..height as usize {
                    assert!(direct[y * pitch..][..row].iter().any(|&b| b != 0xee), "row {y} written");
                    assert!(direct[y * pitch + row..(y + 1) * pitch].iter().all(|&b| b == 0xee), "nothing past row {y}");
                }
                // A buffer of exactly the staged bytes is enough.
                let mut exact = vec![0u8; staged];
                layout
                    .detile(in_place, 0, 0, &mut exact, pitch, pitch * height as usize)
                    .expect("the staging buffer's bytes are enough");
                assert_ne!(VirtualFree(base.cast(), 0, MEM_RELEASE), 0);
            }
        }
    }
}

#[cfg(test)]
mod prelude_upload_tests {
    use super::claim_upload;
    use std::sync::atomic::{AtomicBool, Ordering::Release};

    #[test]
    fn first_upload_clean_skip_and_immediate_same_frame_reupload() {
        let uploaded = AtomicBool::new(false);
        let dirty = AtomicBool::new(true);

        // Frame 1: first upload runs after refresh() detiled into staging.
        assert_eq!(claim_upload(&uploaded, &dirty), Some(true));
        // Second list in the same submission skips redundant copy.
        assert_eq!(claim_upload(&uploaded, &dirty), None);

        // Frame 2: texture unchanged — refresh() does not detile, prelude skips.
        assert_eq!(claim_upload(&uploaded, &dirty), None);

        // Frame 3: texture changed — refresh()/detile() runs BEFORE claim_upload,
        // so upload is claimed on the exact same frame (0 frames late).
        dirty.store(true, Release);
        assert_eq!(claim_upload(&uploaded, &dirty), Some(false));

        // Frame 4: consecutive change (e.g. refresh_front() on every frame)
        // must also upload immediately, never alternating upload/skip.
        dirty.store(true, Release);
        assert_eq!(claim_upload(&uploaded, &dirty), Some(false));
    }

    #[test]
    fn three_buffer_ring_never_displays_stale_frame() {
        let ring: [(AtomicBool, AtomicBool); 3] =
            std::array::from_fn(|_| (AtomicBool::new(false), AtomicBool::new(true)));
        let mut gpu_frame = [0u32; 3];

        // 12 decoded frames cycling through the 3-buffer ring (like Bink intro),
        // with frame 5 repeated once to exercise the clean-frame transition.
        let schedule = [
            (0, 1, true),
            (1, 2, true),
            (2, 3, true),
            (0, 4, true),
            (1, 5, true),
            (1, 5, false), // held frame: unchanged
            (2, 6, true),
            (0, 7, true),
            (1, 8, true),  // immediately after held frame: must NOT be stale!
            (2, 9, true),
            (0, 10, true),
            (1, 11, true),
        ];

        for (slot, video_frame, changed) in schedule {
            let (uploaded, dirty) = &ring[slot];
            if changed {
                dirty.store(true, Release);
            }
            if claim_upload(uploaded, dirty).is_some() {
                gpu_frame[slot] = video_frame;
            }
            assert_eq!(
                gpu_frame[slot], video_frame,
                "slot {slot} displayed stale frame {} instead of {video_frame}",
                gpu_frame[slot]
            );
        }
    }
}

/// How long this PC's card takes to make the allocations a staged texture needs, for
/// `cargo test -p victory-gpu allocation_costs -- --ignored --nocapture`.
#[cfg(test)]
mod allocation_costs {
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::*;

    fn texture(size: u32) -> D3D12_RESOURCE_DESC {
        D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: u64::from(size),
            Height: size,
            DepthOrArraySize: 1,
            MipLevels: 0,
            Format: DXGI_FORMAT_BC7_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        }
    }

    fn buffer(size: u64) -> D3D12_RESOURCE_DESC {
        D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: size,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        }
    }

    fn committed(device: &ID3D12Device, kind: D3D12_HEAP_TYPE, flags: D3D12_HEAP_FLAGS, desc: &D3D12_RESOURCE_DESC) -> ID3D12Resource {
        let heap = D3D12_HEAP_PROPERTIES { Type: kind, ..Default::default() };
        let state = if kind == D3D12_HEAP_TYPE_UPLOAD { D3D12_RESOURCE_STATE_GENERIC_READ } else { D3D12_RESOURCE_STATE_COMMON };
        let mut out = None;
        // SAFETY: plain creation.
        unsafe { device.CreateCommittedResource(&heap, flags, desc, state, None, &mut out) }.expect("committed");
        out.unwrap()
    }

    fn timed(what: &str, n: usize, threads: usize, make: &(dyn Fn(usize) -> ID3D12Resource + Sync)) {
        let began = std::time::Instant::now();
        let all: Vec<_> = std::thread::scope(|s| {
            (0..threads)
                .map(|t| s.spawn(move || (t..n).step_by(threads).map(make).collect::<Vec<_>>()))
                .collect::<Vec<_>>()
                .into_iter()
                .flat_map(|h| h.join().unwrap())
                .collect()
        });
        let took = began.elapsed().as_secs_f64() * 1e3;
        println!("{what}, {threads} thread(s): {n} in {took:.1} ms, {:.0} us each", took * 1e3 / n as f64);
        drop(all);
    }

    /// What a look at how much of a texture is there costs: by questions to
    /// the host, and by the runtime's record of its views.
    #[test]
    #[ignore = "a measurement, not a check"]
    fn look_costs() {
        let _one = crate::watch::one_test_at_a_time();
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc};
        const BLOCK: usize = 64 << 10;
        for (name, blocks, there) in [("350 KB, all there", 6, 6), ("22 MB, all there", 350, 350), ("22 MB, 1 MB there", 350, 16)] {
            let make = || {
                // SAFETY: a reservation of our own, of which the first part
                // is committed and touched.
                unsafe {
                    let at = VirtualAlloc(std::ptr::null(), blocks * BLOCK, MEM_RESERVE, PAGE_READWRITE);
                    VirtualAlloc(at, there * BLOCK, MEM_COMMIT, PAGE_READWRITE);
                    std::ptr::write_bytes(at.cast::<u8>(), 1, there * BLOCK);
                    at as usize
                }
            };
            let (asked, noted) = (make(), make());
            for block in 0..there {
                crate::title_memory_view(noted + block * BLOCK, BLOCK, 9, 0);
            }
            for (how, at) in [("asking the host", asked), ("by the views", noted)] {
                const N: u32 = 200;
                let began = std::time::Instant::now();
                for _ in 0..N {
                    assert_eq!(super::mapped_bytes(at as *const u8, blocks * BLOCK), (there * BLOCK) as u64);
                }
                println!("{name}, {how}: {:.1} us a look", began.elapsed().as_secs_f64() * 1e6 / f64::from(N));
            }
            crate::inplace::views_gone(noted, blocks * BLOCK);
        }
    }

    /// The digest tells every length and every changed byte apart, zeros
    /// among them.
    #[test]
    fn a_digest_tells_bytes_apart() {
        use super::digest;
        let zeros = [0u8; 400];
        let mut seen: Vec<super::Digest> = (0..400).map(|n| digest(&zeros[..n])).collect();
        for at in 0..400 {
            for value in [1u8, 0x80, 0xff] {
                let mut bytes = zeros;
                bytes[at] = value;
                seen.push(digest(&bytes));
            }
        }
        let text: Vec<u8> = (0..400u32).map(|i| ((i * 37) >> 2) as u8).collect();
        for at in 0..399 {
            let mut bytes = text.clone();
            bytes.swap(at, at + 1);
            if bytes != text {
                seen.push(digest(&bytes));
            }
        }
        seen.push(digest(&text));
        let n = seen.len();
        seen.sort_unstable_by_key(|d| d.0);
        seen.dedup();
        assert_eq!(seen.len(), n);
        assert_eq!(digest(&text), digest(&text.clone()));
    }

    /// What a texture met for the first time costs, by step, in
    /// milliseconds a megabyte on one thread: for whether a store of
    /// detiled copies on disk could be worth it (its key is a hash of the
    /// title's bytes, so reading and hashing them stay; `VICTORY_BENCH_FILE`
    /// is a big file to read past the system's cache).
    #[test]
    #[ignore = "a measurement, not a check"]
    fn cold_texture_costs() {
        let Some(host) = crate::host::host() else { return };
        let desc = [3u32, 0, 0, 0, 1024, 0, 1024, 0xb_0001, 98, 1, 0, 0x105, 0, 0];
        // SAFETY: 56 bytes in the description's layout.
        let desc = unsafe { desc.as_ptr().cast::<crate::resource::ResourceDesc>().read_unaligned() };
        let layout = crate::resource::texture_layout(&desc).unwrap().planes[0].layout.clone();
        let size = layout.size as usize;
        let title: Vec<u8> = (0..size).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8).collect();
        let (_buffer, up) = host.upload_buffer(2 * layout.size).unwrap();
        // SAFETY: the mapping.
        let up = unsafe { std::slice::from_raw_parts_mut(up, 2 * size) };
        let mut read = vec![0u8; size];
        const N: u32 = 200;
        let per_mb = |t: std::time::Duration| t.as_secs_f64() * 1e3 / (f64::from(N) * size as f64 / 1e6);
        let timed = |what: &str, f: &mut dyn FnMut()| {
            f();
            let started = std::time::Instant::now();
            (0..N).for_each(|_| f());
            println!("{what}: {:.3} ms/MB", per_mb(started.elapsed()));
        };
        timed("read through the kernel or a safe copy", &mut || {
            std::hint::black_box(crate::host::read_into(title.as_ptr(), &mut read));
        });
        timed("blake3", &mut || {
            std::hint::black_box(blake3::hash(&title));
        });
        timed("digest", &mut || {
            std::hint::black_box(super::digest(&title));
        });
        timed("detiled into upload memory", &mut || {
            let mut at = 0;
            for (mip, m) in layout.mips.iter().enumerate() {
                let pitch = (m.width as usize * 16).next_multiple_of(256);
                let len = pitch * m.height as usize;
                layout.detile(&title, mip as u32, 0, &mut up[at..at + len], pitch, len).unwrap();
                at += len.next_multiple_of(512);
            }
        });
        timed("copied into upload memory", &mut || up[..size].copy_from_slice(&title));
        if let Some(file) = std::env::var_os("VICTORY_BENCH_FILE") {
            use std::os::windows::fs::{FileExt, OpenOptionsExt};
            const NO_BUFFERING: u32 = 0x2000_0000;
            let file = std::fs::OpenOptions::new().read(true).custom_flags(NO_BUFFERING).open(file).unwrap();
            let len = file.metadata().unwrap().len();
            let mut block = vec![0u8; size + 4096];
            let skew = block.as_ptr().align_offset(4096);
            let n = size / 4096 * 4096;
            let mut at = 0u64;
            timed("read from the disk, one request at a time", &mut || {
                at = (at + 7919 * 4096 * 64) % (len - n as u64) / 4096 * 4096;
                file.seek_read(&mut block[skew..skew + n], at).unwrap();
            });
        }
    }

    #[test]
    #[ignore = "a measurement, not a check"]
    fn allocation_costs() {
        let Some(host) = crate::host::host() else { return };
        let device = &host.device;
        let not_zeroed = D3D12_HEAP_FLAG_CREATE_NOT_ZEROED;
        const N: usize = 1000;
        for size in [128u32, 512, 1024] {
            let (t, b) = (texture(size), buffer(u64::from(size * size) * 4 / 3 + 65536));
            println!("-- BC7 {size}x{size}");
            for threads in [1, 4, 8] {
                timed("texture committed", N, threads, &|_| committed(device, D3D12_HEAP_TYPE_DEFAULT, D3D12_HEAP_FLAG_NONE, &t));
                timed("texture committed not zeroed", N, threads, &|_| committed(device, D3D12_HEAP_TYPE_DEFAULT, not_zeroed, &t));
                let mapped = |flags| {
                    let b = &b;
                    move |_| {
                        let r = committed(device, D3D12_HEAP_TYPE_UPLOAD, flags, b);
                        let mut data = std::ptr::null_mut();
                        // SAFETY: a live upload buffer.
                        unsafe { r.Map(0, None, Some(&mut data)) }.unwrap();
                        // SAFETY: the first byte of the mapping (its first touch).
                        unsafe { data.cast::<u8>().write_volatile(1) };
                        r
                    }
                };
                timed("staging committed and mapped", N, threads, &mapped(D3D12_HEAP_FLAG_NONE));
                timed("staging committed and mapped, not zeroed", N, threads, &mapped(not_zeroed));
            }
            // SAFETY: plain query.
            let info = unsafe { device.GetResourceAllocationInfo(0, &[t]) };
            let per_heap = ((64u64 << 20) / info.SizeInBytes).max(1) as usize;
            let heaps: Vec<ID3D12Heap> = (0..N.div_ceil(per_heap))
                .map(|_| {
                    let desc = D3D12_HEAP_DESC {
                        SizeInBytes: per_heap as u64 * info.SizeInBytes,
                        Properties: D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                        Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES | not_zeroed,
                        ..Default::default()
                    };
                    let mut heap = None;
                    // SAFETY: plain creation.
                    unsafe { device.CreateHeap(&desc, &mut heap) }.expect("heap");
                    heap.unwrap()
                })
                .collect();
            let place = |i: usize| {
                let mut out: Option<ID3D12Resource> = None;
                let at = (i % per_heap) as u64 * info.SizeInBytes;
                // SAFETY: a part of a live heap no other texture has.
                unsafe { device.CreatePlacedResource(&heaps[i / per_heap], at, &t, D3D12_RESOURCE_STATE_COMMON, None, &mut out) }.expect("placed");
                out.unwrap()
            };
            timed("texture placed in 64 MB heaps", N, 1, &place);
            timed("texture placed in 64 MB heaps", N, 8, &place);
        }
    }
}

/// `VICTORY_KEEP_LEVELS`: a host copy that replaces one with fewer levels
/// takes the levels both have from it on the card while title memory still
/// holds what the old one was filled from, and from title memory once the
/// title wrote them.
#[cfg(test)]
mod keep_levels_tests {
    use super::*;
    use std::sync::atomic::Ordering::Relaxed;

    /// Whether subresource `sub` of `texture` is, as the card has it, title
    /// level `level` of `tiled` detiled by `layout`.
    fn same_level(
        host: &crate::host::Host,
        texture: &ID3D12Resource,
        sub: u32,
        layout: &victory_formats::texture::Layout,
        tiled: &[u8],
        level: u32,
    ) -> bool {
        // SAFETY: a live texture.
        let d = unsafe { texture.GetDesc() };
        let mut footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
        let (mut rows, mut row_bytes, mut total) = (0u32, 0u64, 0u64);
        // SAFETY: outputs for one subresource.
        unsafe {
            host.device.GetCopyableFootprints(
                &d,
                sub,
                1,
                0,
                Some(&mut footprint),
                Some(&mut rows),
                Some(&mut row_bytes),
                Some(&mut total),
            );
        }
        let pitch = footprint.Footprint.RowPitch as usize;
        let mut expected = vec![0u8; pitch * rows as usize];
        layout.detile(tiled, level, 0, &mut expected, pitch, pitch * rows as usize).unwrap();
        let back = host.read_back_buffer(total).unwrap();
        let list = host.new_list().unwrap();
        list.close();
        list.reset();
        let to = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: a borrowed pointer the location never releases.
            pResource: unsafe { std::mem::transmute_copy(&back) },
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: footprint },
        };
        let from = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: as above.
            pResource: unsafe { std::mem::transmute_copy(texture) },
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: sub },
        };
        // SAFETY: an open list, live resources; the mapping spans the buffer.
        unsafe {
            list.list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
            list.close();
            host.execute(&[&list]);
            let mut data = std::ptr::null_mut();
            back.Map(0, None, Some(&mut data)).unwrap();
            let seen = std::slice::from_raw_parts(data.cast::<u8>(), total as usize);
            let row = row_bytes as usize;
            let same = (0..rows as usize)
                .all(|r| seen[r * pitch..r * pitch + row] == expected[r * pitch..r * pitch + row]);
            back.Unmap(0, None);
            same
        }
    }

    /// One list that uploads the levels of `texture` from `first` on.
    fn upload_levels(host: &crate::host::Host, texture: This, first: u32) {
        let list = host.new_list().unwrap();
        list.close();
        list.reset();
        upload_from(&list, texture, first);
        list.close();
        host.execute(&[&list]);
    }

    /// A placed 256x256 BC7 texture of nine levels in memory of our own
    /// (filled after `seed`), its host copy made from level 2 and uploaded:
    /// the memory, its bytes, the texture, its layout and that copy.
    fn texture_from_level_2(
        host: &crate::host::Host,
        seed: usize,
    ) -> (*mut u8, usize, This, victory_formats::texture::Layout, Arc<crate::resource::HostTexture>) {
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc};
        let desc = [3u32, 0, 0, 0, 256, 0, 256, 0x9_0001, 98, 1, 0, 0x105, 0, 0];
        let whole = crate::resource::placed_bytes(&desc).unwrap() as usize;
        // SAFETY: memory of our own that stays.
        let at = unsafe { VirtualAlloc(std::ptr::null(), whole, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) }.cast::<u8>();
        // SAFETY: as above.
        unsafe { (0..whole).for_each(|i| at.add(i).write((i * 13 + i / 509 + seed) as u8)) };
        let texture = crate::resource::texture_at(at as u64, &desc).unwrap();
        let layout = crate::resource::texture_memory(texture)
            .and_then(|(_, d)| crate::resource::texture_layout(&d).map(|t| t.planes[0].layout.clone()))
            .unwrap();
        crate::resource::want_level(texture, 2);
        let old = crate::resource::host_copy(texture).unwrap();
        assert_eq!(old.base, 2);
        upload_levels(host, texture, 2);
        assert!(old.holds.lock().unwrap().is_some(), "the old copy knows what it was filled from");
        (at, whole, texture, layout, old)
    }

    #[test]
    fn a_replacing_copy_takes_the_levels_unwritten_since_on_the_card() {
        let Some(host) = crate::host::host() else { return };
        if !crate::resource::held_only() || !keep_levels() {
            return;
        }
        for written in [false, true] {
            let (at, whole, texture, layout, old) = texture_from_level_2(host, usize::from(written) * 7 + 3);
            if written {
                // The title writes a level the old copy has (the smallest
                // ones lie first).
                // SAFETY: as above.
                unsafe { at.write(at.read() ^ 0x5a) };
            }
            crate::resource::want_level(texture, 0);
            let new = crate::resource::host_copy(texture).unwrap();
            assert_eq!(new.base, 0);
            assert!(new.serial != old.serial);
            let [kept, on_card, _, not_kept] = [0, 1, 2, 3].map(|i| KEEP[i].load(Relaxed));
            upload_levels(host, texture, 0);
            let [kept_now, on_card_now, _, not_kept_now] = [0, 1, 2, 3].map(|i| KEEP[i].load(Relaxed));
            if written {
                assert!(not_kept_now > not_kept, "levels written since are not taken");
            } else {
                assert!(kept_now > kept && on_card_now >= on_card + 7, "levels 2 to 8 taken on the card");
            }
            // SAFETY: the memory above.
            let tiled = unsafe { std::slice::from_raw_parts(at, whole) };
            for level in [0, 1, 2, 5, 8] {
                assert!(
                    same_level(host, &new.texture, level, &layout, tiled, level),
                    "level {level} (written: {written})"
                );
            }
        }
    }

    /// A copy on the card the prelude cannot make after the detiling left
    /// levels to it: they are detiled into the staging buffer then, the next
    /// refresh detiles every level again, and the new copy is not taken to
    /// hold what title memory holds.
    #[test]
    fn levels_left_to_a_copy_not_made_are_detiled_after_all() {
        let Some(host) = crate::host::host() else { return };
        if !crate::resource::held_only() || !keep_levels() {
            return;
        }
        let (at, whole, texture, layout, _old) = texture_from_level_2(host, 11);
        crate::resource::want_level(texture, 0);
        let new = crate::resource::host_copy(texture).unwrap();
        let staging = staging(texture, &new, 0).unwrap();
        assert!(matches!(*staging.card.lock().unwrap(), Card::Offered(_)));
        staging.refresh();
        assert!(matches!(*staging.card.lock().unwrap(), Card::Kept(_)));
        let upload = PreludeUpload { staging: staging.clone(), copy: new.clone(), resource: texture as usize, on_demand: None };
        assert!(upload.finish_refresh().is_some());
        assert!(upload.card(|_| false).is_none());
        assert!(new.holds.lock().unwrap().is_none());
        assert!(staging.last.lock().unwrap().hash.is_none(), "detiled whole at the next refresh");
        // SAFETY: the memory above.
        let tiled = unsafe { std::slice::from_raw_parts(at.cast_const(), whole) };
        for (i, (footprint, &rows)) in staging.footprints.iter().zip(&staging.rows).enumerate() {
            let (level, _) = staging.part(i);
            let pitch = footprint.Footprint.RowPitch as usize;
            let len = pitch * rows as usize;
            let mut expected = vec![0u8; len];
            layout.detile(tiled, level, 0, &mut expected, pitch, len).unwrap();
            // SAFETY: the subresource's part of the mapped staging buffer.
            let staged =
                unsafe { std::slice::from_raw_parts(staging.data.add(footprint.Offset as usize).cast_const(), len) };
            // (BC7: 16 bytes a block of 4x4.)
            let row = footprint.Footprint.Width.div_ceil(4) as usize * 16;
            let same = (0..rows as usize).all(|r| staged[r * pitch..r * pitch + row] == expected[r * pitch..r * pitch + row]);
            assert!(same, "level {level}");
        }
    }
}

/// Relaxed format casting (`VICTORY_ALIAS_CAST`): the pure parts.
#[cfg(test)]
mod cast_tests {
    use super::*;

    #[test]
    fn only_the_pairs_the_copy_takes_as_the_same_bits_are_cast() {
        assert!(cast_pair(R32_UINT, R9G9B9E5));
        assert!(cast_pair(R32_SINT, R9G9B9E5));
        // (R32_FLOAT is not in the copy's table; the other way round, a
        // texture the host writes as R9G9B9E5, does not exist.)
        assert!(!cast_pair(41, R9G9B9E5));
        assert!(!cast_pair(R9G9B9E5, R32_UINT));
        assert!(!cast_pair(R32_UINT, 41));
        assert!(!cast_pair(R32_UINT, R32_UINT));
        assert!(cast_read_format(R9G9B9E5) && !cast_read_format(R32_UINT));
    }

    #[test]
    fn the_castable_list_is_for_written_r32_textures_alone() {
        const TARGET: u32 = 0x1;
        const DEPTH: u32 = 0x2;
        const UNORDERED: u32 = 0x4;
        assert_eq!(cast_list(R32_UINT, UNORDERED, 1, false), Some([R32_UINT, R9G9B9E5]));
        assert_eq!(cast_list(R32_UINT, TARGET, 1, false), Some([R32_UINT, R9G9B9E5]));
        assert_eq!(cast_list(R32_SINT, TARGET | UNORDERED, 0, false), Some([R32_SINT, R9G9B9E5]));
        // Filled by the title, depth, multisampled, a buffer, another format.
        assert_eq!(cast_list(R32_UINT, 0, 1, false), None);
        assert_eq!(cast_list(R32_UINT, DEPTH | UNORDERED, 1, false), None);
        assert_eq!(cast_list(R32_UINT, TARGET, 4, false), None);
        assert_eq!(cast_list(R32_UINT, UNORDERED, 1, true), None);
        assert_eq!(cast_list(41, UNORDERED, 1, false), None);
        assert_eq!(cast_list(R9G9B9E5, TARGET, 1, false), None);
    }

    #[test]
    fn a_texture_is_made_castable_only_in_a_layout_of_its_legacy_state() {
        assert_eq!(cast_layout(0), Some(D3D12_BARRIER_LAYOUT_COMMON.0));
        assert_eq!(cast_layout(0x4), Some(D3D12_BARRIER_LAYOUT_RENDER_TARGET.0));
        assert_eq!(cast_layout(0x8), Some(D3D12_BARRIER_LAYOUT_UNORDERED_ACCESS.0));
        // Shader reads, copies, both of two: no public layout of their own.
        for state in [0x40, 0x80, 0xc0, 0x400, 0x800, 0xc] {
            assert_eq!(cast_layout(state), None, "{state:#x}");
        }
    }

    #[test]
    fn the_decision_table() {
        use crate::resource::{CAST_MADE, CAST_REFUSED, CAST_WITHOUT};
        // Not a pair casting serves: the copy, uncounted.
        assert_eq!(cast_choice(false, CAST_MADE, 0), Err(None));
        assert_eq!(cast_choice(false, CAST_MADE, Uncast::View as u8), Err(None));
        // A pair, the written texture castable, the view never taken off.
        assert_eq!(cast_choice(true, CAST_MADE, 0), Ok(()));
        // The written texture without the list: why.
        assert_eq!(cast_choice(true, CAST_REFUSED, 0), Err(Some(Uncast::Refused)));
        assert_eq!(cast_choice(true, CAST_WITHOUT, 0), Err(Some(Uncast::Without)));
        assert_eq!(cast_choice(true, 0, 0), Err(Some(Uncast::Without)));
        // Taken off before: its reason, whatever the texture.
        for why in [Uncast::View, Uncast::ReadWritten, Uncast::Library, Uncast::Other] {
            assert_eq!(cast_choice(true, CAST_MADE, why as u8), Err(Some(why)));
        }
    }

    fn uses() -> DrawUses {
        DrawUses { list: 0, reads: Vec::new(), writes: Vec::new() }
    }

    #[test]
    fn a_draw_that_reads_a_cast_view_and_writes_its_texture_is_found_either_way_round() {
        let (source, placed, other) = (0x100, 0x200, 0x300);
        // Read, then written (a target bound after the tables).
        let mut d = uses();
        d.begin(1);
        assert!(d.read(source, placed));
        assert_eq!(d.write(other), Vec::<usize>::new());
        assert_eq!(d.write(source), vec![placed]);
        // Written, then read (an unordered access view before the shader view).
        let mut d = uses();
        d.begin(1);
        d.write(source);
        assert!(!d.read(source, placed));
        assert!(d.read(other, placed));
    }

    #[test]
    fn what_a_draw_did_is_forgotten_at_the_next_one_and_in_another_list() {
        let (source, placed) = (0x100, 0x200);
        let mut d = uses();
        d.begin(1);
        d.write(source);
        d.begin(1);
        assert!(d.read(source, placed), "the write was the last draw's");
        d.of(2);
        assert_eq!(d.write(source), Vec::<usize>::new(), "the read was another list's");
        d.of(2);
        assert!(!d.read(source, placed), "the same list goes on");
    }

    #[test]
    fn a_view_of_the_whole_texture_is_made_for_the_dimensions_the_title_has() {
        for (dimension, kind) in [
            (4, D3D12_SRV_DIMENSION_TEXTURE2D),
            (5, D3D12_SRV_DIMENSION_TEXTURE2DARRAY),
            (8, D3D12_SRV_DIMENSION_TEXTURE3D),
        ] {
            let view = whole_view(R9G9B9E5, dimension, 4, 6).unwrap();
            assert_eq!(view.ViewDimension, kind);
            assert_eq!(view.Format.0 as u32, R9G9B9E5);
            assert_eq!(view.Shader4ComponentMapping, D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING);
        }
        // SAFETY: the member the dimension says.
        let array = unsafe { whole_view(R9G9B9E5, 5, 4, 6).unwrap().Anonymous.Texture2DArray };
        assert_eq!((array.MipLevels, array.ArraySize, array.FirstArraySlice), (4, 6, 0));
        // Multisampled, cubes, 1D: none.
        for dimension in [2, 3, 6, 7, 9, 10] {
            assert!(whole_view(R9G9B9E5, dimension, 1, 1).is_none(), "{dimension}");
        }
    }
}
