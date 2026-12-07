# Jaxe .2 runtime review for Vicity

On 7 December 2026 the Jaxe Git remote's HEAD and v2026.12.07.2 tag both resolved to
`f5227c30b5fe9ecd855eb2a30ae99cbbe3da23aa`. Its sole parent,
`a89edfb947d093e6ebf7dc9b0924e2fd537136f1`, resolved from v2026.12.07.1.
This review covers the runtime portion of that one commit (34 changed files overall).
Vicity comparisons use `saka-at/vicity:rt-30fps` at
`18a13b19de603067c474c2812feb60de07df0afe`. The open drafts through #24 were
checked for overlap. Jaxe credits its source under GPL-3.0-or-later. The Vicity
change below uses its own descriptor and retirement code. [MrEikka's source delta](https://git.gtahub.st/MrEikka/jaxe/commit/f5227c30b5fe9ecd855eb2a30ae99cbbe3da23aa) · [Release notes](https://git.gtahub.st/MrEikka/jaxe/releases/tag/v2026.12.07.2)

## Resource lifetime

Jaxe tags resources with an alias-pool placement generation. At a drained
submission boundary it rechecks descriptor records and clears dead views of
older placements. Vicity resolves overlapping title textures in
`resource::alias_of`, places host textures in blocks in `pool.rs` and uses
`SetPrivateDataInterface` to keep their allocation alive. A new picture size
alone proves neither a dead view nor a reusable allocation. In particular,
`host::retire_resource` includes queued submissions and honors the burial lag.

Vicity has a narrower ownership boundary. A dynamic raw view can leave a
slot-owned COM reference. A later list-owned table at that index can keep its own
resources in `Held`. When `draw::State::let_go_held` cleared that table,
`HostHeap::null_range` overwrote the descriptors but left the earlier slot
reference alive. It also returned early if the bulk null-descriptor allocation
failed, even though its caller proceeded to release the slots and retire the list's resources.

Draft #26 retires the old slot references after writing nulls to both descriptor
ranges and before returning them to the allocator. Individual null writes cover
bulk allocation failure. The change touches only ranges already selected for
nulling. Other slots, active lists and title descriptors keep their owners.
Shader output, cache keys, formats and settings are unaffected. Savings depend
on slot reuse and other references. Attribution to a particular resize symptom
requires Windows evidence. Feature branch `sak0a:gpu/retire-nulled-slot-resources`,
head `8c48f520740c9a932d1c92ea6c47b29460627c2a`. [Draft PR #26](https://github.com/saka-at/vicity/pull/26)

## Other runtime changes

| Jaxe change | Vicity evidence and decision |
|---|---|
| Launch-time stream budget | Jaxe's `release/jaxe.ps1` subtracts the maximum dedicated-usage counter across adapters and a fixed 5,500 or 9,000 MB allowance from nominal capacity, clamps to a 1,500 MB floor and the console limit, and otherwise uses a capacity table. Vicity already offers an explicit title ceiling in `victory-loader/src/stream_limits.rs` (`pool_values` clamps the Series S field). Title streamed bytes, host copies and reusable room in placed blocks are different quantities. `Host::video_memory` reads the selected adapter's process budget and usage. `resource::room_to` accounts for reusable block space and anticipated allocations. Subtracting other applications again from that budget would double-charge pressure. A launch sample cannot predict later budget cuts or RT allocations. Keep the explicit ceiling and dynamic host policy. |
| Busy-place hang | Jaxe wraps the title's slot-size check and allocation in its recursive lock. Vicity already implements that detour in `victory-loader/src/range_alloc.rs::slot_ensure_locked` with matching entry, caller, lock and unlock checks, plus a free-node guard. `apps/victory/src/run.rs` invokes the opt-in patch. Enabling it generally would change the default and needs title-build and contention validation. |
| Phone photo readback | Jaxe's `list::copy_into_block` now brackets a title texture's flattened subresource using its submitted layout and this list's covering barriers. Vicity’s `list::read_back` already calls `ensure_state(..., COPY_SOURCE)` for a typed texture readback. Its `CopyMemoryToMemoryX` entry (`list::copy_memory`) takes addresses and a length, uses `host/place.rs::place_copy` for buffer shadows or defers a CPU copy. Neither the photo’s active path nor a texture subresource identity follows from those addresses alone. A guessed texture barrier could target a different alias. |
| Fullscreen and No Signal mode | Jaxe reverses the .1 oversized-chain tearing veto and one-pixel-short default. It adds shell fullscreen marking and preserves the short window and tearing suppression as a workaround. Vicity’s `lifecycle::borderless_screen` and `borderless_style` already select a whole monitor and popup style. `host.rs::present_flags` gates tearing by sync interval and the chain’s negotiated capability. Monitor size does not impose Jaxe's veto. A specific DSC/taskbar failure in this window path needs reproduction before adding a one-pixel setting. |
| Compile and crash-data defaults | Jaxe migrates saved compile/crash-data settings. Vicity has a live compile wait in `pipeline/make.rs`, all-or-none builder dispatch handling in `pipeline.rs`, and distinct full, light and fault DRED modes in `host.rs`. Jaxe also improves enhanced-barrier breadcrumb reporting, a diagnostic change. The release's percentage is unverified for Vicity. Preserve user choices and diagnostics. |
| Binding plans and HDR | Vicity's `pipeline.rs` constructs `TablePlan` once per `Translated`, accessed through the shared shader in `pipeline/host.rs::Stage`. Jaxe's HDR optimization targets its periodic factory/output walk in `hdr::Follow`. There is no matching `IsCurrent` poll in Vicity’s GPU crate. Neither change warrants a second feature branch. |

## Windows handoff

The Mac review used source inspection and a diff check. Compile and run
`nulling_a_dynamic_range_retires_only_its_slot_references` on a Windows machine
with a working D3D12 device. The test returns early without a host. Check that
its assertions actually run. Exercise list-owned tables after slot-owned raw
views, including raw twins, and validate on the debug layer through list
completion and reuse. Inspect the individual-null fallback under simulated
descriptor-block allocation failure. On the RX 9070 XT, compare repeated
render-size changes at identical settings and after fences drain. Record
local budget, local and nonlocal usage, outstanding retirement and frame time.
A reduction in slot ownership can precede physical heap release. There are no
Windows, image-quality, residency or performance results in this review.
