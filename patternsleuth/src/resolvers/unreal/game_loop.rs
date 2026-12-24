use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::fmt::Debug;

use futures::future::{join, join_all};
use iced_x86::{FlowControl, Mnemonic, OpKind, Register};
use patternsleuth_scanner::Pattern;

use crate::{
    Image, MemoryTrait,
    disassemble::{Control, disassemble},
    resolvers::{AsyncContext, bail_out, ensure_one, impl_resolver_singleton, unreal::util},
};

#[derive(Debug, PartialEq)]
#[cfg_attr(
    feature = "serde-resolvers",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct Main(pub u64);
impl_resolver_singleton!(collect, Main);
impl_resolver_singleton!(PEImage, Main, |ctx| async {
    let strings = ctx.scan(util::utf16_pattern("UnrealEngine4\0")).await;
    let refs = util::scan_xrefs(ctx, &strings).await;
    let fns = util::root_functions(ctx, &refs)?;
    Ok(Self(ensure_one(fns)?))
});
impl_resolver_singleton!(ElfImage, Main, |_ctx| async {
    crate::resolvers::bail_out!("ElfImage unimplemented");
});

#[derive(Debug, PartialEq)]
#[cfg_attr(
    feature = "serde-resolvers",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct FEngineLoopTick(pub u64);
impl_resolver_singleton!(collect, FEngineLoopTick);
impl_resolver_singleton!(PEImage, FEngineLoopTick, |ctx| async {
    // intersect the always-present anchor with each secondary and union the results
    let primary = "t.IdleWhenNotForeground\0";
    let secondaries = ["r.OneFrameThreadLag\0", "FEngineLoop::Tick.Benchmarking\0"];

    let primary_strings = ctx.scan(util::utf16_pattern(primary)).await;
    let primary_fns = util::root_functions(ctx, &util::scan_xrefs(ctx, &primary_strings).await)?;

    let secondary_fns: Vec<Vec<_>> = join_all(secondaries.map(|s| async move {
        let strings = ctx.scan(util::utf16_pattern(s)).await;
        util::root_functions(ctx, &util::scan_xrefs(ctx, &strings).await)
    }))
    .await
    .into_iter()
    .collect::<Result<Vec<_>, _>>()?;

    let mut candidates: Vec<u64> = vec![];
    for sec in &secondary_fns {
        for f in &primary_fns {
            if sec.contains(f) && !candidates.contains(f) {
                candidates.push(*f);
            }
        }
    }

    Ok(Self(ensure_one(candidates)?))
});
impl_resolver_singleton!(ElfImage, FEngineLoopTick, |_ctx| async {
    crate::resolvers::bail_out!("ElfImage unimplemented");
});

#[derive(Debug, PartialEq)]
#[cfg_attr(
    feature = "serde-resolvers",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct UGameEngineTick(pub u64);
impl_resolver_singleton!(collect, UGameEngineTick);

impl_resolver_singleton!(PEImage, UGameEngineTick, |ctx| async {
    let img = ctx.image();
    let strings = ["causeevent=\0", "CAUSEEVENT \0"];
    let (refs, vtables) = join(
        async {
            let strings: Vec<_> = join_all(strings.map(|s| ctx.scan(util::utf16_pattern(s))))
                .await
                .into_iter()
                .flatten()
                .collect();
            util::scan_xrefs(ctx, &strings).await
        },
        game_engine_vtables(ctx),
    )
    .await;
    let entries: HashSet<u64> = vtables.into_iter().flatten().collect();

    // Some games removed the strings.
    // Tick is the only function in the vtable that ticks a world.
    if refs.is_empty() {
        let fns = entries.into_iter().filter(|f| ticks_world(img, *f));
        return Ok(UGameEngineTick(ensure_one(fns)?));
    }

    let mut fns = HashSet::new();
    for r in refs {
        match img.get_root_function(r) {
            Ok(Some(f)) => fns.extend([f.range.start]),
            // Packers can hide the exception directory.
            // The closest vtable entry before the reference is used if its code leads there.
            _ => fns.extend(
                entries
                    .iter()
                    .copied()
                    .filter(|f| *f <= r)
                    .max()
                    .filter(|f| leads_to(img, *f, r)),
            ),
        }
    }

    // Games can have a copy of the function in their own engine class.
    let engine_fns: Vec<_> = fns.intersection(&entries).copied().collect();
    if !engine_fns.is_empty() {
        return Ok(UGameEngineTick(ensure_one(engine_fns)?));
    }

    // Tick is virtual so something has to point to it.
    let pointers = join_all(
        fns.into_iter()
            .map(|f| ctx.scan_tagged(f, Pattern::from_bytes(f.to_le_bytes().to_vec()).unwrap())),
    )
    .await;
    let mut fns: Vec<_> = pointers
        .iter()
        .filter(|(_, _, pointers)| !pointers.is_empty())
        .map(|(f, _, _)| *f)
        .collect();
    // Some protectors relocate the vtables themselves, so the pointers can still be wrong.
    if fns.is_empty() {
        fns = pointers.iter().map(|(f, _, _)| *f).collect();
    }
    Ok(UGameEngineTick(ensure_one(fns)?))
});

fn is_code(img: &Image<'_>, address: u64) -> bool {
    img.memory
        .get_section_containing(address)
        .is_ok_and(|s| s.kind() == object::SectionKind::Text)
}

/// Returns the targets of every `lea r64, [rip+disp32]` and of every direct call
/// in the first `limit` instructions of `f`.
fn lea_and_call_targets(img: &Image<'_>, f: u64, limit: usize) -> (Vec<u64>, Vec<u64>) {
    let mut leas = vec![];
    let mut calls = vec![];
    let mut count = 0;
    // Bad code only ends the search early.
    let _ = disassemble(img, f, |inst| {
        count += 1;
        if count > limit {
            return Ok(Control::Exit);
        }
        if inst.mnemonic() == Mnemonic::Lea && inst.memory_base() == Register::RIP {
            leas.push(inst.memory_displacement64());
        }
        if inst.flow_control() == FlowControl::Call {
            calls.push(inst.near_branch_target());
        }
        Ok(Control::Continue)
    });
    (leas, calls)
}

/// Returns the entries of the vtables that the UGameEngine constructor writes.
/// The constructor is found through the registration of the class.
/// Vtables of base classes can be in the result too.
async fn game_engine_vtables(ctx: &AsyncContext<'_>) -> Vec<Vec<u64>> {
    let img = ctx.image();

    // The registration uses the class name without the U.
    // Depending on the version it points to its own string or to the second character of "UGameEngine".
    // Unoptimized code points to the first character and adds 2 to it.
    let is_char = |address| {
        img.memory
            .u16_le(address)
            .is_ok_and(|c| (0x20..0x7f).contains(&c))
    };
    let mut names = vec![];
    for name in ctx.scan(util::utf16_pattern("GameEngine\0")).await {
        if img.memory.u16_le(name - 2) == Ok(b'U' as u16) {
            names.extend([name, name - 2]);
        } else if !is_char(name - 2) || !is_char(name - 4) {
            // Names that end in GameEngine are skipped.
            names.push(name);
        }
    }

    // Collect the function pointers that are passed along with the name.
    let mut fns = vec![];
    for r in util::scan_xrefs(ctx, &names).await {
        let mut range = r - 0x90..r + 0x180;
        if let Ok(Some(f)) = img.get_function(r) {
            range = range.start.max(f.range.start)..range.end.min(f.range.end);
        }
        let Ok(code) = img.memory.range(range.clone()) else {
            continue;
        };
        for (address, inst) in range.zip(code.windows(7)) {
            if matches!(inst, [0x48 | 0x4c, 0x8d, modrm, ..] if modrm & 0xc7 == 0x05) {
                fns.extend(img.memory.rip4(address + 3));
            }
        }
        // Up to 4.10 the constructor is used in a function template instead.
        if let Some(body) = lea_and_call_targets(img, r, 20).1.first() {
            fns.extend(lea_and_call_targets(img, *body, 150).0);
        }
    }
    fns.retain(|f| is_code(img, *f));

    // The registered function is small and calls the constructor.
    let mut seen = HashSet::new();
    let mut leas = HashSet::new();
    for f in fns {
        if seen.insert(f) {
            let (l, calls) = lea_and_call_targets(img, f, 40);
            leas.extend(l);
            for f in calls {
                if seen.insert(f) {
                    leas.extend(lea_and_call_targets(img, f, 600).0);
                }
            }
        }
    }

    // Some protectors move functions and leave a jump to them behind.
    let follow_jump = |f| match img.memory.u8(f) {
        Ok(0xe9) => img.memory.rip4(f + 1).unwrap_or(f),
        _ => f,
    };

    leas.into_iter()
        .filter(|t| !is_code(img, *t))
        .map(|t| {
            (0..128)
                .map_while(|i| img.memory.ptr(t + i * 8).ok().filter(|f| is_code(img, *f)))
                .map(follow_jump)
                .collect::<Vec<_>>()
        })
        .filter(|t| t.len() >= 48)
        .collect()
}

/// Whether `f` contains the call `World->Tick(LEVELTICK_All, DeltaSeconds)`.
fn ticks_world(img: &Image<'_>, f: u64) -> bool {
    let mut tick_type = false;
    let mut delta_seconds = false;
    let mut found = false;
    let _ = disassemble(img, f, |inst| {
        if Some(f) != img.get_root_function(inst.ip())?.map(|f| f.range.start) {
            return Ok(Control::Break);
        }
        match inst.flow_control() {
            FlowControl::Next => match inst.mnemonic() {
                Mnemonic::Mov if inst.op0_register() == Register::EDX => {
                    tick_type = inst.op1_kind() == OpKind::Immediate32 && inst.immediate32() == 2;
                }
                Mnemonic::Movaps if inst.op0_register() == Register::XMM2 => {
                    delta_seconds = inst.op1_kind() == OpKind::Register;
                }
                _ => {}
            },
            flow => {
                if flow == FlowControl::Call && tick_type && delta_seconds {
                    found = true;
                    return Ok(Control::Exit);
                }
                tick_type = false;
                delta_seconds = false;
            }
        }
        Ok(Control::Continue)
    });
    found
}

/// Whether the code at `f` can reach `address` without leaving the function.
fn leads_to(img: &Image<'_>, f: u64, address: u64) -> bool {
    let mut found = false;
    let _ = disassemble(img, f, |inst| {
        if inst.ip() == address {
            found = true;
            return Ok(Control::Exit);
        }
        Ok(match inst.flow_control() {
            _ if !(f..f + 0x4000).contains(&inst.ip()) => Control::Break,
            FlowControl::IndirectBranch | FlowControl::Interrupt | FlowControl::Exception => {
                Control::Break
            }
            _ => Control::Continue,
        })
    });
    found
}

// on linux we use u16"causeevent="
impl_resolver_singleton!(ElfImage, UGameEngineTick, |ctx| async {
    let strings = ["causeevent=\0", "CAUSEEVENT \0"];
    let strings: Vec<_> = join_all(strings.map(|s| ctx.scan(util::utf16_pattern(s))))
        .await
        .into_iter()
        .flatten()
        .collect();

    let refs = util::scan_xrefs(ctx, &strings).await;

    let fns = util::root_functions(ctx, &refs)?;

    Ok(UGameEngineTick(ensure_one(fns)?))
});

/// int32_t FEngineLoop::Init(class FEngineLoop* this)
#[derive(Debug, PartialEq)]
#[cfg_attr(
    feature = "serde-resolvers",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct FEngineLoopInit(pub u64);
impl_resolver_singleton!(collect, FEngineLoopInit);

impl_resolver_singleton!(PEImage, FEngineLoopInit, |ctx| async {
    let search_strings = [
        "FEngineLoop::Init\0",
        "Failed to load UnrealEd Engine class '%s'.",
        "One or more modules failed PostEngineInit",
    ];
    let strings = join_all(
        search_strings
            .into_iter()
            .map(|s| ctx.scan(util::utf16_pattern(s))),
    )
    .await
    .into_iter()
    .flatten()
    .collect::<Vec<_>>();

    let refs = util::scan_xrefs(ctx, &strings).await;
    let fns = util::root_functions(ctx, &refs)?;
    Ok(Self(ensure_one(fns)?))
});

impl_resolver_singleton!(ElfImage, FEngineLoopInit, |ctx| async {
    let search_strings = [
        util::utf8_pattern("FEngineLoop::Init\0"),
        // this is a standalone function called by FEngineLoopInit
        // util::utf16_pattern("Failed to load UnrealEd Engine class '%s'."),
        util::utf16_pattern("One or more modules failed PostEngineInit"),
    ];
    let strings = join_all(search_strings.into_iter().map(|s| ctx.scan(s)))
        .await
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();

    let refs = util::scan_xrefs(ctx, &strings).await;
    let fns = util::root_functions(ctx, &refs)?;
    Ok(Self(ensure_one(fns)?))
});

/// void UWorld::Tick(ELevelTick TickType, float DeltaSeconds)
#[derive(Debug, PartialEq)]
#[cfg_attr(
    feature = "serde-resolvers",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct UWorldTick(pub u64);
impl_resolver_singleton!(collect, UWorldTick);
impl_resolver_singleton!(PEImage, UWorldTick, |ctx| async {
    const UWORLD_TICK_SPECIFIC: &[&str] = &[
        "TickInGamePerfTrackersRT\0",
        "UWorld_Tick\0",
        "%d PAWN SPAWNS THIS FRAME! \0",
        "World Tick Time\0",
        "Tick Time\0",
        "GT Tickable Time\0",
        "Net Tick Time\0",
        "Nav Tick Time\0",
        "Update Camera Time\0",
        "Finish Async Trace Time\0",
        "Reset Async Trace Time\0",
        "Net Broadcast Tick Time\0",
        "TickGroups\0",
    ];

    const UWORLD_TICK_GENERIC: &[&str] = &[
        "Your connection to the host has been lost.\0",
        "ConnectionFailed\0",
        "Media\0",
    ];

    let n_specific = UWORLD_TICK_SPECIFIC.len();

    let str_results = join_all(
        UWORLD_TICK_SPECIFIC
            .iter()
            .chain(UWORLD_TICK_GENERIC.iter())
            .enumerate()
            .map(|(i, s)| ctx.scan_tagged(i, util::utf16_pattern(s))),
    )
    .await;

    let xref_results = join_all(
        str_results
            .into_iter()
            .map(
                |(idx, _pattern, addrs)| async move { (idx, util::scan_xrefs(ctx, &addrs).await) },
            ),
    )
    .await;

    // bin each xref to its containing root function
    let mut fn_anchors: HashMap<u64, HashSet<usize>> = HashMap::new();
    let mut fn_size: HashMap<u64, u64> = HashMap::new();
    for (idx, refs) in xref_results {
        for r in refs {
            if let Some(f) = ctx.image().get_root_function(r)? {
                fn_anchors.entry(f.range.start).or_default().insert(idx);
                fn_size
                    .entry(f.range.start)
                    .or_insert(f.range.end - f.range.start);
            }
        }
    }
    if fn_anchors.is_empty() {
        bail_out!("no UWorld::Tick anchor string referenced inside a function");
    }

    // rank key: (#specific, #total, #generic, span), all descending.
    let score = |fn_addr: &u64| {
        let set = &fn_anchors[fn_addr];
        let spec = set.iter().filter(|&&i| i < n_specific).count();
        (spec, set.len(), set.len() - spec, fn_size[fn_addr])
    };

    let mut fns = fn_anchors.keys().copied().collect::<Vec<_>>();
    fns.sort_by_key(|f| Reverse(score(f)));
    let best = fns[0];
    let (best_spec, best_total, _best_gen, best_size) = score(&best);

    if best_spec == 0 && (best_total < 2 || best_size < 0x800) {
        bail_out!("only generic net anchors on a small fn");
    }

    // require a strict winner
    if fns.len() > 1 && score(&fns[1]) == score(&best) {
        bail_out!("ambiguous UWorld::Tick candidates");
    }

    Ok(UWorldTick(best))
});
impl_resolver_singleton!(ElfImage, UWorldTick, |_ctx| async {
    crate::resolvers::bail_out!("ElfImage unimplemented");
});
