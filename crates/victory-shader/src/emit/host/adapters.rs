//! The host's graphics adapters as DXGI lists them, with their outputs, and
//! which of them [`super::create_preferred_device`] takes, found without
//! making a device: for `victory adapters` (the gate's pre-flight) and the
//! runtime's startup lines.
//!
//! A PC with an integrated and a discrete adapter can give the integrated
//! one by default, and the desktop's output can belong to the adapter the
//! title does not render on (its frames then go across adapters to be
//! shown). Both were found only in logs after unattended runs went wrong
//! (docs/gate.md).

use windows::Win32::Graphics::Dxgi::*;
use windows::core::Interface;

/// One display output of an adapter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Output {
    /// Its device name (`\\.\DISPLAY1`).
    pub device_name: String,
    /// Its desktop rectangle: left, top, right, bottom.
    pub desktop: [i32; 4],
    /// Whether it is part of the desktop.
    pub attached: bool,
}

impl Output {
    /// The desktop's primary output is the one whose rectangle holds 0,0.
    pub fn is_primary(&self) -> bool {
        let [left, top, right, bottom] = self.desktop;
        self.attached && left <= 0 && 0 < right && top <= 0 && 0 < bottom
    }
}

/// One adapter as DXGI lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Adapter {
    /// Its place in DXGI's list (`EnumAdapters1`): what a numeric
    /// `VICTORY_D3D12_ADAPTER` names.
    pub index: u32,
    pub name: String,
    pub vendor_id: u32,
    pub device_id: u32,
    pub dedicated_mb: u64,
    /// The software adapter (WARP, the basic render driver): never picked.
    pub software: bool,
    /// The adapter's LUID (low, high part), which a device names it by.
    pub luid: (u32, i32),
    pub outputs: Vec<Output>,
}

impl Adapter {
    /// Whether one of its outputs is the desktop's primary output.
    pub fn owns_primary_output(&self) -> bool {
        self.outputs.iter().any(Output::is_primary)
    }
}

/// The adapters and DXGI's high-performance order of them.
#[derive(Clone, Debug, Default)]
pub struct Listing {
    pub adapters: Vec<Adapter>,
    /// Indices into DXGI's list in high-performance order (empty where
    /// DXGI cannot give the order).
    pub high_performance: Vec<u32>,
}

impl Listing {
    pub fn get(&self, index: u32) -> Option<&Adapter> {
        self.adapters.iter().find(|a| a.index == index)
    }

    /// Which adapter `create_preferred_device` would take with
    /// `requested` (`VICTORY_D3D12_ADAPTER`, trimmed).
    pub fn pick(&self, requested: &str) -> Pick {
        pick(requested, &self.adapters, &self.high_performance)
    }
}

/// How an adapter is picked, and which.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pick {
    /// `VICTORY_D3D12_ADAPTER` is its index.
    ByIndex(u32),
    /// `VICTORY_D3D12_ADAPTER` is part of its name (a number that is no
    /// adapter's index here is read as a name: `9070`).
    ByName(u32),
    /// `VICTORY_D3D12_ADAPTER` names no hardware adapter: no device is made.
    NoMatch,
    /// No pin: the first hardware adapter in DXGI's high-performance order.
    /// Expected, not certain: the runtime takes it only if a device with
    /// shader model 6.6 can be made on it, else the next one.
    HighPerformance(u32),
    /// No pin and no high-performance order: DXGI's default adapter.
    Default(u32),
    /// No pin and no hardware adapter at all.
    NoHardware,
}

impl Pick {
    pub fn index(self) -> Option<u32> {
        match self {
            Pick::ByIndex(i) | Pick::ByName(i) | Pick::HighPerformance(i) | Pick::Default(i) => {
                Some(i)
            }
            Pick::NoMatch | Pick::NoHardware => None,
        }
    }

    /// Whether the pick is what the runtime is expected to take rather than
    /// what it takes for certain (the unpinned cases need a device made to
    /// be sure).
    pub fn expected(self) -> bool {
        matches!(self, Pick::HighPerformance(_) | Pick::Default(_))
    }

    /// How it was picked, in words.
    pub fn describe(self, requested: &str) -> String {
        match self {
            Pick::ByIndex(_) => format!("pinned by index (VICTORY_D3D12_ADAPTER={requested})"),
            Pick::ByName(_) if requested.parse::<u32>().is_ok() => format!(
                "pinned by name (VICTORY_D3D12_ADAPTER={requested} is no adapter's index here, \
                 so it is read as part of a name)"
            ),
            Pick::ByName(_) => format!("pinned by name (VICTORY_D3D12_ADAPTER={requested})"),
            Pick::NoMatch => format!(
                "VICTORY_D3D12_ADAPTER={requested} matched no hardware adapter: the layer makes \
                 no device and renders nothing"
            ),
            Pick::HighPerformance(_) => "expected: the first hardware adapter in DXGI's \
                 high-performance order (no VICTORY_D3D12_ADAPTER); the layer takes it if a \
                 device with shader model 6.6 can be made on it, else the next one"
                .to_owned(),
            Pick::Default(_) => {
                "expected: DXGI's default adapter (no VICTORY_D3D12_ADAPTER, and DXGI gives no \
                 high-performance order)"
                    .to_owned()
            }
            Pick::NoHardware => "no hardware adapter: the layer makes no hardware device".to_owned(),
        }
    }
}

/// The adapter an explicit `VICTORY_D3D12_ADAPTER` names. A number that is
/// an adapter's index here names that adapter (and a software one there
/// matches nothing); any other value, a number included, is matched
/// against the hardware adapters' names, without regard to case.
pub fn pin(requested: &str, adapters: &[Adapter]) -> Pick {
    if let Ok(index) = requested.parse::<u32>()
        && let Some(adapter) = adapters.iter().find(|a| a.index == index)
    {
        return if adapter.software { Pick::NoMatch } else { Pick::ByIndex(index) };
    }
    let wanted = requested.to_lowercase();
    adapters
        .iter()
        .filter(|a| !a.software && !wanted.is_empty())
        .find(|a| a.name.to_lowercase().contains(&wanted))
        .map_or(Pick::NoMatch, |a| Pick::ByName(a.index))
}

/// The adapter `create_preferred_device` takes, in its order: an explicit
/// pin, else the first hardware adapter in the high-performance order,
/// else DXGI's default (the first in its list).
pub fn pick(requested: &str, adapters: &[Adapter], high_performance: &[u32]) -> Pick {
    let requested = requested.trim();
    if !requested.is_empty() {
        return pin(requested, adapters);
    }
    let hardware = |index: u32| adapters.iter().any(|a| a.index == index && !a.software);
    if let Some(&index) = high_performance.iter().find(|&&i| hardware(i)) {
        return Pick::HighPerformance(index);
    }
    match adapters.iter().min_by_key(|a| a.index) {
        Some(first) if !first.software => Pick::Default(first.index),
        _ => Pick::NoHardware,
    }
}

/// The adapter that owns the desktop's primary output, and that output.
pub fn primary_owner(adapters: &[Adapter]) -> Option<(&Adapter, &Output)> {
    adapters.iter().find_map(|a| a.outputs.iter().find(|o| o.is_primary()).map(|o| (a, o)))
}

/// Where the title's frames are shown, against where they are rendered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Presentation {
    /// The rendering adapter owns the desktop's primary output.
    Same { output: String },
    /// Another adapter owns it: the frames go across adapters.
    Across { output: String, owner: String },
    /// No adapter's output holds the desktop's 0,0.
    Unknown,
}

/// Whether the adapter with `render_luid` owns the desktop's primary output.
pub fn presentation(adapters: &[Adapter], render_luid: (u32, i32)) -> Presentation {
    match primary_owner(adapters) {
        Some((owner, output)) if owner.luid == render_luid => {
            Presentation::Same { output: output.device_name.clone() }
        }
        Some((owner, output)) => Presentation::Across {
            output: output.device_name.clone(),
            owner: owner.name.clone(),
        },
        None => Presentation::Unknown,
    }
}

/// The output a borderless window of the adapter with `render_luid` covers
/// (`VICTORY_BORDERLESS`): the desktop's primary output where it is that
/// adapter's, else the first of its outputs on the desktop; `None` where it
/// has none (a window on another adapter's monitor is shown across
/// adapters).
pub fn screen_of(adapters: &[Adapter], render_luid: (u32, i32)) -> Option<&Output> {
    let adapter = adapters.iter().find(|a| a.luid == render_luid)?;
    adapter.outputs.iter().find(|o| o.is_primary()).or_else(|| adapter.outputs.iter().find(|o| o.attached))
}

/// `VICTORY_D3D12_ADAPTER`, trimmed (empty when unset).
pub fn requested() -> String {
    std::env::var("VICTORY_D3D12_ADAPTER").unwrap_or_default().trim().to_owned()
}

fn text(wide: &[u16]) -> String {
    String::from_utf16_lossy(wide).trim_end_matches('\0').trim().to_owned()
}

/// Every adapter of `factory` with its outputs, in DXGI's order. Only DXGI
/// queries: no device is made.
pub fn enumerate(factory: &IDXGIFactory1) -> windows::core::Result<Vec<Adapter>> {
    let mut adapters = Vec::new();
    // SAFETY: plain DXGI enumeration and descriptions.
    unsafe {
        for index in 0.. {
            let Ok(adapter) = factory.EnumAdapters1(index) else {
                break;
            };
            let desc = adapter.GetDesc1()?;
            let mut outputs = Vec::new();
            for o in 0.. {
                let Ok(output) = adapter.EnumOutputs(o) else {
                    break;
                };
                if let Ok(d) = output.GetDesc() {
                    let r = d.DesktopCoordinates;
                    outputs.push(Output {
                        device_name: text(&d.DeviceName),
                        desktop: [r.left, r.top, r.right, r.bottom],
                        attached: d.AttachedToDesktop.as_bool(),
                    });
                }
            }
            adapters.push(Adapter {
                index,
                name: text(&desc.Description),
                vendor_id: desc.VendorId,
                device_id: desc.DeviceId,
                dedicated_mb: (desc.DedicatedVideoMemory >> 20) as u64,
                software: super::software(&desc),
                luid: (desc.AdapterLuid.LowPart, desc.AdapterLuid.HighPart),
                outputs,
            });
        }
    }
    Ok(adapters)
}

/// The adapters, their outputs and the high-performance order. Only DXGI
/// queries: no device is made.
pub fn list() -> windows::core::Result<Listing> {
    // SAFETY: plain DXGI factory creation and enumeration.
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))?;
        let adapters = enumerate(&factory)?;
        let mut high_performance = Vec::new();
        if let Ok(factory) = factory.cast::<IDXGIFactory6>() {
            for i in 0.. {
                let Ok(adapter) = factory.EnumAdapterByGpuPreference::<IDXGIAdapter1>(
                    i,
                    DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE,
                ) else {
                    break;
                };
                let Ok(desc) = adapter.GetDesc1() else {
                    continue;
                };
                let luid = (desc.AdapterLuid.LowPart, desc.AdapterLuid.HighPart);
                if let Some(a) = adapters.iter().find(|a| a.luid == luid) {
                    high_performance.push(a.index);
                }
            }
        }
        Ok(Listing { adapters, high_performance })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output(name: &str, desktop: [i32; 4]) -> Output {
        Output { device_name: name.to_owned(), desktop, attached: true }
    }

    fn adapter(index: u32, name: &str, mb: u64, software: bool, outputs: Vec<Output>) -> Adapter {
        Adapter {
            index,
            name: name.to_owned(),
            vendor_id: 0x1002,
            device_id: index,
            dedicated_mb: mb,
            software,
            luid: (100 + index, 0),
            outputs,
        }
    }

    /// This PC on 2026-12-02: the integrated adapter owns the only output,
    /// the RX 9070 XT has none (its monitor off), then the basic renderer.
    fn this_pc() -> Vec<Adapter> {
        vec![
            adapter(0, "AMD Radeon(TM) Graphics", 485, false, vec![output(r"\\.\DISPLAY1", [0, 0, 3840, 2160])]),
            adapter(1, "AMD Radeon RX 9070 XT", 16304, false, vec![]),
            adapter(2, "Microsoft Basic Render Driver", 0, true, vec![]),
        ]
    }

    #[test]
    fn a_number_is_an_index_only_where_there_is_one() {
        let pc = this_pc();
        assert_eq!(pin("1", &pc), Pick::ByIndex(1));
        assert_eq!(pin("0", &pc), Pick::ByIndex(0));
        // 9070 is no index here: the name holds it.
        assert_eq!(pin("9070", &pc), Pick::ByName(1));
        assert!(Pick::ByName(1).describe("9070").contains("no adapter's index here"));
        // The software adapter's index matches nothing, nor does its name.
        assert_eq!(pin("2", &pc), Pick::NoMatch);
        assert_eq!(pin("basic render", &pc), Pick::NoMatch);
        // A number neither an index nor in a name; the warm test's pin.
        assert_eq!(pin(&u32::MAX.to_string(), &pc), Pick::NoMatch);
        assert_eq!(pin("RX 9070", &pc), Pick::ByName(1));
        assert_eq!(pin("rx 9070", &pc), Pick::ByName(1));
        assert_eq!(pin("Radeon", &pc), Pick::ByName(0), "the first in DXGI's order");
    }

    #[test]
    fn unpinned_takes_the_high_performance_order_then_the_default() {
        let pc = this_pc();
        assert_eq!(pick("", &pc, &[1, 0, 2]), Pick::HighPerformance(1));
        assert_eq!(pick("  ", &pc, &[2, 0, 1]), Pick::HighPerformance(0), "software skipped");
        assert_eq!(pick("", &pc, &[]), Pick::Default(0));
        assert_eq!(pick(" 9070 ", &pc, &[0]), Pick::ByName(1), "a pin wins, trimmed");
        let software_only = vec![adapter(0, "Microsoft Basic Render Driver", 0, true, vec![])];
        assert_eq!(pick("", &software_only, &[0]), Pick::NoHardware);
        assert_eq!(pick("", &[], &[]), Pick::NoHardware);
        assert!(Pick::HighPerformance(1).expected() && !Pick::ByName(1).expected());
        assert_eq!(Pick::NoMatch.index(), None);
    }

    #[test]
    fn the_primary_output_is_the_one_at_the_origin() {
        let pc = this_pc();
        let (owner, out) = primary_owner(&pc).unwrap();
        assert_eq!((owner.index, out.device_name.as_str()), (0, r"\\.\DISPLAY1"));
        assert!(pc[0].owns_primary_output() && !pc[1].owns_primary_output());
        assert_eq!(
            presentation(&pc, pc[1].luid),
            Presentation::Across { output: r"\\.\DISPLAY1".into(), owner: "AMD Radeon(TM) Graphics".into() }
        );
        assert_eq!(presentation(&pc, pc[0].luid), Presentation::Same { output: r"\\.\DISPLAY1".into() });
        // A second monitor left of the primary one, on the discrete card.
        let mut two = this_pc();
        two[1].outputs.push(output(r"\\.\DISPLAY2", [-1920, 0, 0, 1080]));
        assert_eq!(primary_owner(&two).unwrap().0.index, 0);
        // The discrete card's monitor made primary.
        let mut moved = this_pc();
        moved[0].outputs[0].desktop = [3840, 0, 7680, 2160];
        moved[1].outputs.push(output(r"\\.\DISPLAY2", [0, 0, 3840, 2160]));
        assert_eq!(presentation(&moved, moved[1].luid), Presentation::Same { output: r"\\.\DISPLAY2".into() });
        // An output not on the desktop does not count; none at all is unknown.
        let mut off = this_pc();
        off[0].outputs[0].attached = false;
        assert_eq!(primary_owner(&off), None);
        assert_eq!(presentation(&off, off[1].luid), Presentation::Unknown);
    }

    /// Borderless: a monitor of the adapter that renders, never another's.
    #[test]
    fn a_borderless_window_covers_a_monitor_of_the_rendering_adapter() {
        let pc = this_pc();
        // The integrated adapter's only monitor; the discrete card has none.
        assert_eq!(screen_of(&pc, pc[0].luid).map(|o| o.device_name.as_str()), Some(r"\\.\DISPLAY1"));
        assert_eq!(screen_of(&pc, pc[1].luid), None);
        assert_eq!(screen_of(&pc, (999, 0)), None, "an adapter not listed");
        // A second monitor left of the primary one, on the discrete card:
        // that one, not the primary.
        let mut two = this_pc();
        two[1].outputs.push(output(r"\\.\DISPLAY2", [-2560, 0, 0, 1440]));
        assert_eq!(screen_of(&two, two[1].luid).map(|o| o.desktop), Some([-2560, 0, 0, 1440]));
        // The discrete card owns the primary one and another: the primary.
        let mut moved = this_pc();
        moved[0].outputs[0].desktop = [3840, 0, 7680, 2160];
        moved[1].outputs.push(output(r"\\.\DISPLAY3", [-1920, 0, 0, 1080]));
        moved[1].outputs.push(output(r"\\.\DISPLAY2", [0, 0, 2560, 1440]));
        assert_eq!(screen_of(&moved, moved[1].luid).map(|o| o.device_name.as_str()), Some(r"\\.\DISPLAY2"));
        // An output not on the desktop is not covered.
        let mut off = this_pc();
        off[1].outputs.push(Output { attached: false, ..output(r"\\.\DISPLAY2", [0, 0, 0, 0]) });
        assert_eq!(screen_of(&off, off[1].luid), None);
    }
}
