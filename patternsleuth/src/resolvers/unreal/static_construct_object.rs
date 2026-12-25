use std::{collections::HashSet, fmt::Debug};

use futures::{future::join_all, join};
use patternsleuth_scanner::Pattern;

use crate::{
    MemoryTrait,
    disassemble::{Control, disassemble},
    resolvers::{Result, ensure_one, impl_resolver_singleton, try_ensure_one, unreal::util},
};

/// class UObject * __cdecl StaticConstructObject_Internal(struct FStaticConstructObjectParameters const &)
#[derive(Debug, PartialEq)]
#[cfg_attr(
    feature = "serde-resolvers",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct StaticConstructObjectInternal(pub u64);
impl_resolver_singleton!(collect, StaticConstructObjectInternal);
impl_resolver_singleton!(ElfImage, StaticConstructObjectInternal, |ctx| async {
    if let Ok(flags) = ctx
        .resolve(StaticConstructObjectInternalClassFlags::resolver())
        .await
    {
        return Ok(Self(flags.0));
    }

    let any = join!(
        ctx.resolve(StaticConstructObjectInternalPatterns::resolver()),
        ctx.resolve(StaticConstructObjectInternalString::resolver()),
    );

    Ok(Self(*ensure_one(
        [any.0.map(|r| r.0), any.1.map(|r| r.0)]
            .iter()
            .filter_map(|r| r.as_ref().ok()),
    )?))
});

// The patterns are not used here because they also match NewObject and plugin functions.
impl_resolver_singleton!(PEImage, StaticConstructObjectInternal, |ctx| async {
    use iced_x86::FlowControl;

    use crate::disassemble::disassemble_single;

    let any = join!(
        ctx.resolve(StaticConstructObjectInternalClassFlags::resolver()),
        ctx.resolve(StaticConstructObjectInternalString::resolver()),
    );

    // In some protected games the address that gets called only jumps to the function.
    if let (Ok(flags), Ok(string)) = (&any.0, &any.1)
        && let Some(inst) = disassemble_single(ctx.image(), string.0)?
        && inst.flow_control() == FlowControl::UnconditionalBranch
        && inst.near_branch_target() == flags.0
    {
        return Ok(Self(string.0));
    }

    Ok(Self(*ensure_one(
        [any.0.map(|r| r.0), any.1.map(|r| r.0)]
            .iter()
            .filter_map(|r| r.as_ref().ok()),
    )?))
});

#[derive(Debug, PartialEq)]
#[cfg_attr(
    feature = "serde-resolvers",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct StaticConstructObjectInternalPatterns(pub u64);
impl_resolver_singleton!(all, StaticConstructObjectInternalPatterns, |ctx| async {
    let patterns = [
        "48 89 44 24 28 C7 44 24 20 00 00 00 00 E8 | ?? ?? ?? ?? 48 8B 5C 24 ?? 48 8B ?? 24",
        "E8 | ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? C0 E9 ?? 32 88 ?? ?? ?? ?? 80 E1 01 30 88 ?? ?? ?? ?? 48",
        "E8 | ?? ?? ?? ?? 48 8B D8 48 39 75 30 74 15",
        /*
               03f4df3f c6  44  24       MOV        byte ptr [RSP  + local_88 ],0x0
                        30  00
               03f4df44 0f  57  c0       XORPS      XMM0 ,XMM0
               03f4df47 0f  11  44       MOVUPS     xmmword ptr [RSP  + local_80[0] ],XMM0
                        24  38
               03f4df4c 4c  89  ff       MOV        RDI ,R15
               03f4df4f e8  2c  b6       CALL       StaticConstructObject_Internal                   undefined StaticConstructObject_
                        02  03
               03f4df54 48  89  c3       MOV        RBX ,RAX

        */
        "c6 44 24 30  00 0f 57 c0 0f 11 44 24 38 4c 89 ff e8 | ?? ?? ?? ?? 48 89",
    ];

    let res = join_all(patterns.iter().map(|p| ctx.scan(Pattern::new(p).unwrap()))).await;

    Ok(Self(try_ensure_one(res.iter().flatten().map(
        |a| -> Result<_> { Ok(ctx.image().memory.rip4(*a)?) },
    ))?))
});

#[derive(Debug, PartialEq)]
#[cfg_attr(
    feature = "serde-resolvers",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct StaticConstructObjectInternalString(pub u64);
impl_resolver_singleton!(collect, StaticConstructObjectInternalString);
impl_resolver_singleton!(ElfImage, StaticConstructObjectInternalString, |ctx| async {
    let strings = ctx
        .scan(util::utf16_pattern(
            "NewObject with empty name can\'t be used to create default",
        ))
        .await;
    let refs = util::scan_xrefs(ctx, &strings).await;
    let target_addr = refs
        .iter()
        .take(6)
        .flat_map(|&addr| -> Option<Vec<(u64, u64)>> {
            // find e8 call
            let mut callsites = Vec::default();
            // ...06f83ff0 is the real one?
            disassemble(ctx.image(), addr, |inst| {
                let cur = inst.ip();
                if !(addr..addr + 130).contains(&cur) {
                    return Ok(Control::Break);
                }
                if !inst.is_call_near_indirect() && inst.is_call_near() {
                    // eprintln!("Found call to @ {:08x}", inst.ip_rel_memory_address());
                    callsites.push(inst.ip_rel_memory_address());
                }
                Ok(Control::Continue)
            })
            .ok()?;
            // eprintln!("");
            // the seq is always
            // call FStaticConstructObjectParameters::FStaticConstructObjectParameters .0
            // call StaticConstructObjectInternal .1

            let callsites = callsites
                .iter()
                .zip(callsites.iter().skip(1))
                .map(|(&x, &y)| (x, y))
                .collect::<Vec<_>>();
            Some(callsites)
        })
        .reduce(|x, y| {
            let x: HashSet<(u64, u64)> = HashSet::from_iter(x);
            let y: HashSet<(u64, u64)> = HashSet::from_iter(y);
            let z = x.intersection(&y);
            z.cloned().collect()
        })
        .unwrap_or_default();
    Ok(Self(ensure_one(target_addr)?.1))
});

impl_resolver_singleton!(PEImage, StaticConstructObjectInternalString, |ctx| async {
    use std::collections::HashMap;

    use iced_x86::{Code, FlowControl, OpKind, Register};
    use itertools::Itertools;

    use crate::{
        Image, MemoryTrait,
        disassemble::disassemble_single,
        resolvers::{Result, bail_out},
    };

    // StaticConstructObject_Internal contains magic RF-flags test
    fn check_is_static_construct(img: &Image<'_>, f: u64) -> Result<bool> {
        let mut is = false;
        disassemble(img, f, |inst| {
            let cur = inst.ip();
            if Some(f) != img.get_root_function(cur)?.map(|f| f.range.start) {
                return Ok(Control::Break);
            }

            if inst.immediate32() == 0x10000080 {
                is = true;
                return Ok(Control::Exit);
            }

            Ok(Control::Continue)
        })?;
        Ok(is)
    }

    // phase 1: class-name anchors
    fn check_is_new_object(img: &Image<'_>, f: u64) -> Result<bool> {
        let cmp = "NewObject with empty name can't"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect_vec();

        let check = |f| -> Result<bool> {
            let mut is = false;
            disassemble(img, f, |inst| {
                let cur = inst.ip();
                if Some(f) != img.get_root_function(cur)?.map(|f| f.range.start) {
                    return Ok(Control::Break);
                }

                if inst.code() == Code::Lea_r64_m
                    && inst.memory_base() == Register::RIP
                    && inst.op0_kind() == OpKind::Register
                    && inst.op1_kind() == OpKind::Memory
                {
                    let ptr = inst.ip_rel_memory_address();
                    if img
                        .memory
                        .range(ptr..ptr + cmp.len() as u64)
                        .map(|data| data == cmp)
                        .unwrap_or(false)
                    {
                        is = true;
                        return Ok(Control::Exit);
                    }
                }

                Ok(Control::Continue)
            })?;
            Ok(is)
        };

        if check(f)? {
            return Ok(true);
        } else {
            // sometimes can be a call deep so check all outgoing calls as well
            for call in util::find_calls(img, f)? {
                let mut f = call.callee;
                // sometimes there's a jmp stub between
                if let Some(inst) = disassemble_single(img, f)?
                    && inst.flow_control() == FlowControl::UnconditionalBranch
                {
                    f = inst.near_branch_target();
                }

                if check(f)? {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    let strings = join_all(
        [
            "UBehaviorTreeManager\0",
            "ULeaderboardFlushCallbackProxy\0",
            "UPlayMontageCallbackProxy\0",
        ]
        .iter()
        .map(|s| {
            ctx.scan(
                Pattern::from_bytes(s.encode_utf16().flat_map(u16::to_le_bytes).collect()).unwrap(),
            )
        }),
    )
    .await;

    let refs_indirect = join_all(
        strings
            .iter()
            .flatten()
            .map(|s| ctx.scan(Pattern::from_bytes(u64::to_le_bytes(*s).into()).unwrap())),
    )
    .await;

    let refs = join_all(
        strings
            .iter()
            .flatten()
            .chain(refs_indirect.iter().flatten())
            .flat_map(|s| {
                [
                    ctx.scan(Pattern::new(format!("48 8d ?? X0x{s:X}")).unwrap()),
                    ctx.scan(Pattern::new(format!("4c 8d ?? X0x{s:X}")).unwrap()),
                    ctx.scan(Pattern::new(format!("48 8d ?? X0x{:X}", s + 2)).unwrap()),
                    ctx.scan(Pattern::new(format!("4c 8d ?? X0x{:X}", s + 2)).unwrap()),
                ]
            }),
    )
    .await;

    let fns = refs
        .into_iter()
        .flatten()
        .map(|r| -> Result<_> { Ok(ctx.image().get_root_function(r)?.map(|f| f.range.start)) })
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .flatten();

    let new_object = {
        let mut fns = fns.collect_vec();

        let mut new_object = None;
        for f in &fns {
            if check_is_new_object(ctx.image(), *f)? {
                new_object = Some(*f);
                break;
            }
        }

        'root: for _ in 0..2 {
            #[derive(Clone, Copy)]
            enum CallType {
                Call,
                Jump,
            }

            if new_object.is_none() {
                let calls = join_all(fns.into_iter().flat_map(|f| {
                    [
                        ctx.scan_tagged2(
                            CallType::Call,
                            Pattern::new(format!("e8 X0x{f:x}")).unwrap(),
                        ),
                        ctx.scan_tagged2(
                            CallType::Jump,
                            Pattern::new(format!("e9 X0x{f:x}")).unwrap(),
                        ),
                    ]
                }))
                .await;

                fns = calls
                    .into_iter()
                    .flatten()
                    .map(|(t, r)| -> Result<_> {
                        Ok(match t {
                            CallType::Call => {
                                ctx.image().get_root_function(r)?.map(|f| f.range.start)
                            }
                            CallType::Jump => Some(r),
                        })
                    })
                    .collect::<Result<Vec<_>>>()?
                    .into_iter()
                    .flatten()
                    .collect_vec();
            }

            for f in &fns {
                if check_is_new_object(ctx.image(), *f)? {
                    new_object = Some(*f);
                    break 'root;
                }
            }
        }
        new_object
    };

    if let Some(new_object) = new_object {
        let mut checked = HashSet::new();
        for call in util::find_calls(ctx.image(), new_object)? {
            if checked.insert(call.callee) {
                let mut f = call.callee;
                if let Some(inst) = disassemble_single(ctx.image(), f)?
                    && inst.flow_control() == FlowControl::UnconditionalBranch
                {
                    f = inst.near_branch_target();
                }

                if check_is_static_construct(ctx.image(), f)? {
                    return Ok(Self(call.callee));
                }
            }
        }
        // try one call deeper
        for f in checked.clone().into_iter() {
            for call in util::find_calls(ctx.image(), f)? {
                if checked.insert(call.callee)
                    && check_is_static_construct(ctx.image(), call.callee)?
                {
                    return Ok(Self(call.callee));
                }
            }
        }
    }

    // phase 2: empty-name consensus
    let deref_thunk = |mut callee: u64| -> Result<u64> {
        if let Some(inst) = disassemble_single(ctx.image(), callee)?
            && inst.flow_control() == FlowControl::UnconditionalBranch
        {
            callee = inst.near_branch_target();
        }
        Ok(callee)
    };

    let strings = ctx
        .scan(util::utf16_pattern(
            "NewObject with empty name can't be used to create default",
        ))
        .await;
    let refs = util::scan_xrefs(ctx, &strings).await;
    let new_object_fns = refs
        .iter()
        .filter_map(|r| {
            ctx.image()
                .get_root_function(*r)
                .ok()
                .flatten()
                .map(|f| f.range.start)
        })
        .collect::<HashSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();

    let mut counts: HashMap<u64, usize> = HashMap::new();
    for depth in 0..2 {
        for &f in &new_object_fns {
            for call in util::find_calls(ctx.image(), f)? {
                let callee = deref_thunk(call.callee)?;
                if depth == 0 {
                    if check_is_static_construct(ctx.image(), callee)? {
                        *counts.entry(callee).or_default() += 1;
                    }
                } else {
                    for inner in util::find_calls(ctx.image(), callee)? {
                        let inner = deref_thunk(inner.callee)?;
                        if check_is_static_construct(ctx.image(), inner)? {
                            *counts.entry(inner).or_default() += 1;
                        }
                    }
                }
            }
        }
        if !counts.is_empty() {
            break;
        }
    }

    let Some((addr, _)) = counts.into_iter().max_by_key(|(_, n)| *n) else {
        bail_out!("could not find StaticConstructObject_Internal call");
    };
    Ok(Self(addr))
});

#[derive(Debug, PartialEq)]
#[cfg_attr(
    feature = "serde-resolvers",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct StaticConstructObjectInternalClassFlags(pub u64);
impl_resolver_singleton!(all, StaticConstructObjectInternalClassFlags, |ctx| async {
    use iced_x86::{Code, FlowControl, Instruction, Mnemonic, OpKind, Register};
    use itertools::Itertools;

    use crate::{Image, image::ImageType, resolvers::Context};

    // Some protected games have no exception directory, or one that is not filled in.
    fn has_functions(img: &Image<'_>, code: &[u64]) -> bool {
        #[cfg(feature = "image-pe")]
        if let ImageType::PEImage(pe) = &img.image_type
            && pe.exception_directory_range.is_empty()
        {
            return false;
        }
        code.iter()
            .any(|address| matches!(img.get_root_function(*address), Ok(Some(_))))
    }

    // Every instruction that can run after `from` in the same function.
    fn instructions_after(
        img: &Image<'_>,
        from: u64,
        has_functions: bool,
    ) -> Result<Vec<Instruction>> {
        let function = if has_functions {
            Some(
                img.get_root_function(from)?
                    .context("not in a function")?
                    .range
                    .start,
            )
        } else {
            None
        };

        let mut instructions = vec![];
        disassemble(img, from, |inst| {
            let inside = if function.is_some() {
                img.get_root_function(inst.ip())?.map(|f| f.range.start) == function
            } else {
                inst.ip().abs_diff(from) < 0x1000
            };
            if !inside {
                return Ok(Control::Break);
            }
            instructions.push(*inst);
            Ok(Control::Continue)
        })?;
        Ok(instructions)
    }

    // StaticAllocateObject gets the address of bRecycledSubobject after the ClassFlags test.
    // ClassConstructor is only called if bRecycledSubobject is still false.
    // CreateDefaultObject also tests ClassFlags and calls ClassConstructor, but it has no such check.
    fn constructs_object(
        img: &Image<'_>,
        after_test: u64,
        class_flags: u64,
        has_functions: bool,
    ) -> Result<bool> {
        let instructions = instructions_after(img, after_test, has_functions)?;
        // On Linux rsp changes while the arguments are pushed.
        // The bool is found by the store that clears it instead.
        let is_elf = util::is_elf(img);
        let locals = instructions
            .iter()
            .filter(|i| {
                let is_cleared = i.code() == Code::Mov_rm8_imm8 && i.immediate8() == 0;
                (i.mnemonic() == Mnemonic::Lea || is_elf && is_cleared)
                    && matches!(i.memory_base(), Register::RSP | Register::RBP)
            })
            .map(|i| (i.memory_base(), i.memory_displacement64()))
            .collect::<HashSet<_>>();

        // ClassConstructor is stored shortly before ClassFlags in UClass.
        let is_constructor = |i: &Instruction| {
            i.op_kinds().any(|k| k == OpKind::Memory)
                && !matches!(i.memory_base(), Register::RSP | Register::RIP)
                && (0x10..=0x30).contains(&class_flags.wrapping_sub(i.memory_displacement64()))
        };

        for recycled in instructions.iter().filter(|i| {
            matches!(i.code(), Code::Cmp_rm8_imm8 | Code::Cmp_rm8_r8)
                && locals.contains(&(i.memory_base(), i.memory_displacement64()))
        }) {
            for constructor in instructions_after(img, recycled.next_ip(), has_functions)?
                .iter()
                .filter(|i| is_constructor(i))
            {
                if constructor.flow_control() == FlowControl::IndirectCall {
                    return Ok(true);
                }
                if constructor.code() == Code::Mov_r64_rm64
                    && instructions_after(img, constructor.next_ip(), has_functions)?
                        .iter()
                        .any(|i| {
                            i.flow_control() == FlowControl::IndirectCall
                                && i.op0_kind() == OpKind::Register
                                && i.op0_register() == constructor.op0_register()
                        })
                {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    // test dword ptr [class + ClassFlags], CLASS_Native | CLASS_Intrinsic
    let tests = join_all(
        [
            "f7 10000??? ?? 00 00 00 80 00 00 10 |",
            "f7 84 24 ?? 00 00 00 80 00 00 10 |",
        ]
        .iter()
        .map(|p| ctx.scan(Pattern::new(p).unwrap())),
    )
    .await
    .concat();

    // mov reg, CLASS_Native | CLASS_Intrinsic
    // and reg, dword ptr [class + ClassFlags]
    let loads = join_all(
        [
            "10111??? 80 00 00 10 23 10?????? ?? 00 00 00 |",
            "10111??? 80 00 00 10 0100???? 23 10?????? ?? 00 00 00 |",
            "10111??? 80 00 00 10 0100???? 23 10???100 24 ?? 00 00 00 |",
        ]
        .iter()
        .filter(|_| util::is_elf(ctx.image()))
        .map(|p| ctx.scan(Pattern::new(p).unwrap())),
    )
    .await
    .concat();

    let img = ctx.image();
    let has_functions = has_functions(img, &tests);
    let mut found = vec![];
    // The offset of ClassFlags is followed by the immediate only if it is in the same instruction.
    let tests = tests.into_iter().map(|address| (address, address - 8));
    let loads = loads.into_iter().map(|address| (address, address - 4));
    for (after_test, class_flags) in tests.chain(loads) {
        let class_flags = img.memory.u32_le(class_flags)? as u64;
        if constructs_object(img, after_test, class_flags, has_functions).unwrap_or(false) {
            found.push(after_test);
        }
    }

    if has_functions {
        let fns = util::root_functions(ctx, &found)?;
        if util::is_elf(img) {
            // It is inlined in a few functions up to 4.10, but those are called far less often.
            let mut calls = vec![];
            for f in fns.into_iter().unique() {
                calls.push((util::scan_xcalls(ctx, &[f]).await.len(), f));
            }
            calls.sort_unstable_by(|a, b| b.cmp(a));
            return match calls[..] {
                [(_, f)] => Ok(Self(f)),
                [(most, f), (next, _), ..] if most > next * 4 => Ok(Self(f)),
                _ => Ok(Self(ensure_one(calls.into_iter().map(|(_, f)| f))?)),
            };
        }
        return Ok(Self(ensure_one(fns)?));
    }

    // Without function bounds the start is the closest address before the test that is called.
    let after_test = ensure_one(found)?;
    let starts = (0..0x20).map(|i| (after_test & !0xf) - i * 0x10);
    let calls = join_all(
        starts.map(|s| ctx.scan_tagged2(s, Pattern::new(format!("e8 X0x{s:x}")).unwrap())),
    )
    .await;
    let start = calls
        .iter()
        .find(|c| c.len() > 1)
        .context("could not find the start of StaticConstructObject_Internal")?;
    Ok(Self(start[0].0))
});
