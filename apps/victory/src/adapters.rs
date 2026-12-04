//! `victory adapters`: the graphics adapters DXGI lists, with their outputs,
//! the one the layer would render on with this environment
//! (`VICTORY_D3D12_ADAPTER`) and the one that owns the desktop's primary
//! output. Makes no D3D12 device: only DXGI queries, so it is safe to run
//! before a run (scripts/gate.ps1's pre-flight; docs/gate.md).

use anyhow::Result;
use victory_shader::emit::host::adapters::{self, Adapter, Listing, Pick};

use crate::gate::Json;

fn hex(n: u32) -> String {
    format!("{n:#06x}")
}

fn adapter_json(a: &Adapter, listing: &Listing) -> Json {
    let rank = listing.high_performance.iter().position(|&i| i == a.index);
    Json::obj()
        .with("index", u64::from(a.index))
        .with("name", a.name.as_str())
        .with("vendor_id", hex(a.vendor_id))
        .with("device_id", hex(a.device_id))
        .with("dedicated_mb", a.dedicated_mb)
        .with("software", a.software)
        .with("high_performance_rank", rank.map(|r| r + 1))
        .with("owns_primary_output", a.owns_primary_output())
        .with(
            "outputs",
            a.outputs
                .iter()
                .map(|o| {
                    Json::obj()
                        .with("device_name", o.device_name.as_str())
                        .with("desktop", o.desktop.iter().map(|&v| Json::from(f64::from(v))).collect::<Vec<_>>())
                        .with("attached_to_desktop", o.attached)
                        .with("primary", o.is_primary())
                })
                .collect::<Vec<_>>(),
        )
}

/// The listing and the pick as JSON (`--json`; gate.ps1 reads it).
fn to_json(listing: &Listing, requested: &str, pick: Pick) -> Json {
    let picked = pick.index().and_then(|i| listing.get(i));
    let owner = adapters::primary_owner(&listing.adapters);
    Json::obj()
        .with("schema", "victory-adapters/1")
        .with("requested", (!requested.is_empty()).then_some(requested))
        .with("adapters", listing.adapters.iter().map(|a| adapter_json(a, listing)).collect::<Vec<_>>())
        .with(
            "pick",
            Json::obj()
                .with("index", picked.map(|a| u64::from(a.index)))
                .with("name", picked.map(|a| a.name.as_str()))
                .with("how", pick.describe(requested))
                .with("expected", pick.expected())
                .with("dedicated_mb", picked.map(|a| a.dedicated_mb))
                .with("owns_primary_output", picked.map(Adapter::owns_primary_output)),
        )
        .with(
            "primary_output",
            owner.map(|(a, o)| {
                Json::obj()
                    .with("device_name", o.device_name.as_str())
                    .with("adapter_index", u64::from(a.index))
                    .with("adapter", a.name.as_str())
            }),
        )
}

/// The listing and the pick for people.
fn text(listing: &Listing, requested: &str, pick: Pick) -> String {
    use std::fmt::Write as _;
    let mut o = String::new();
    for a in &listing.adapters {
        let rank = listing.high_performance.iter().position(|&i| i == a.index);
        let _ = writeln!(
            o,
            "adapter {}  \"{}\"  vendor {} device {}  {} MB dedicated  {}{}",
            a.index,
            a.name,
            hex(a.vendor_id),
            hex(a.device_id),
            a.dedicated_mb,
            if a.software { "software" } else { "hardware" },
            rank.map_or(String::new(), |r| format!("  high-performance order {}", r + 1))
        );
        if a.outputs.is_empty() {
            let _ = writeln!(o, "  no outputs");
        }
        for out in &a.outputs {
            let [l, t, r, b] = out.desktop;
            let _ = writeln!(
                o,
                "  output {}  desktop {l},{t} to {r},{b}  {}{}",
                out.device_name,
                if out.attached { "attached to the desktop" } else { "not attached to the desktop" },
                if out.is_primary() { "  primary" } else { "" }
            );
        }
    }
    let picked = pick.index().and_then(|i| listing.get(i));
    let _ = writeln!(
        o,
        "would pick       {}: {}",
        picked.map_or("none".to_owned(), |a| format!("adapter {} \"{}\"", a.index, a.name)),
        pick.describe(requested)
    );
    let owner = adapters::primary_owner(&listing.adapters);
    let _ = writeln!(
        o,
        "primary output   {}",
        owner.map_or("none (no output holds the desktop's 0,0)".to_owned(), |(a, out)| format!(
            "{} on adapter {} \"{}\"",
            out.device_name, a.index, a.name
        ))
    );
    if let (Some(p), Some((a, _))) = (picked, owner)
        && p.index != a.index
    {
        let _ = writeln!(
            o,
            "WARNING: presenting across adapters: the desktop's primary output belongs to \"{}\", the title would render on \"{}\"",
            a.name, p.name
        );
    }
    o
}

pub fn run(json: bool) -> Result<()> {
    let listing = adapters::list().map_err(|e| anyhow::anyhow!("listing the adapters (DXGI): {e}"))?;
    let requested = adapters::requested();
    let pick = listing.pick(&requested);
    if json {
        print!("{}", to_json(&listing, &requested, pick).pretty());
    } else {
        print!("{}", text(&listing, &requested, pick));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use victory_shader::emit::host::adapters::Output;

    fn this_pc() -> Listing {
        let adapter = |index: u32, name: &str, mb: u64, software: bool, outputs: Vec<Output>| Adapter {
            index,
            name: name.to_owned(),
            vendor_id: 0x1002,
            device_id: 0x7550,
            dedicated_mb: mb,
            software,
            luid: (index, 0),
            outputs,
        };
        let display = Output { device_name: r"\\.\DISPLAY1".into(), desktop: [0, 0, 3840, 2160], attached: true };
        Listing {
            adapters: vec![
                adapter(0, "AMD Radeon(TM) Graphics", 485, false, vec![display]),
                adapter(1, "AMD Radeon RX 9070 XT", 16304, false, vec![]),
                adapter(2, "Microsoft Basic Render Driver", 0, true, vec![]),
            ],
            high_performance: vec![1, 0, 2],
        }
    }

    #[test]
    fn the_pick_and_the_primary_output_are_in_the_json() {
        let pc = this_pc();
        let j = Json::parse(&to_json(&pc, "RX 9070", pc.pick("RX 9070")).pretty()).unwrap();
        assert_eq!(j.at(&["pick", "name"]).and_then(Json::str), Some("AMD Radeon RX 9070 XT"));
        assert_eq!(j.at(&["pick", "dedicated_mb"]).and_then(Json::num), Some(16304.0));
        assert_eq!(j.at(&["pick", "owns_primary_output"]), Some(&Json::Bool(false)));
        assert_eq!(j.at(&["pick", "expected"]), Some(&Json::Bool(false)));
        assert_eq!(j.at(&["primary_output", "adapter"]).and_then(Json::str), Some("AMD Radeon(TM) Graphics"));
        assert_eq!(j.at(&["requested"]).and_then(Json::str), Some("RX 9070"));
        // Nothing matched: no index, the reason in words.
        let j = Json::parse(&to_json(&pc, "4090", pc.pick("4090")).pretty()).unwrap();
        assert_eq!(j.at(&["pick", "index"]), Some(&Json::Null));
        assert!(j.at(&["pick", "how"]).and_then(Json::str).unwrap().contains("matched no hardware adapter"));
    }

    #[test]
    fn the_text_warns_of_presenting_across_adapters() {
        let pc = this_pc();
        let t = text(&pc, "", pc.pick(""));
        assert!(t.contains("would pick       adapter 1 \"AMD Radeon RX 9070 XT\": expected"), "{t}");
        assert!(t.contains("WARNING: presenting across adapters"), "{t}");
        assert!(t.contains(r"primary output   \\.\DISPLAY1 on adapter 0"), "{t}");
        let t = text(&pc, "0", pc.pick("0"));
        assert!(!t.contains("WARNING"), "{t}");
    }
}
