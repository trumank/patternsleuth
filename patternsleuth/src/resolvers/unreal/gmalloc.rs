use std::fmt::Debug;

use futures::{future::join_all, join};
use iced_x86::{Code, OpKind, Register};
use itertools::Itertools;
use patternsleuth_scanner::Pattern;

use crate::{
    MemoryTrait,
    disassemble::{Control, disassemble},
    resolvers::{Result, impl_resolver_singleton, try_ensure_one, unreal::util},
};

#[derive(Debug, PartialEq)]
#[cfg_attr(
    feature = "serde-resolvers",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct GMalloc(pub u64);
impl_resolver_singleton!(collect, GMalloc);

impl_resolver_singleton!(PEImage, GMalloc, |ctx| async {
    use crate::{Image, resolvers::ensure_one};
    use iced_x86::{Decoder, DecoderOptions, FlowControl, Mnemonic};
    use std::collections::HashMap;

    /// Vtable offsets of FMalloc::Malloc, FMalloc::Realloc and FMalloc::Free.
    const LAYOUTS: [[u32; 3]; 7] = [
        [0x18, 0x20, 0x28], // 4.4 to 4.11
        [0x10, 0x18, 0x20], // 4.2 and 4.12 to 4.24
        [0x10, 0x20, 0x30], // 4.25 to 5.1
        [0x20, 0x30, 0x40], // 5.2
        [0x28, 0x38, 0x48], // 5.3 and up
        [0x20, 0x28, 0x30], // 4.11 with a function added by the game
        [0x30, 0x40, 0x50], // 5.5 with a function added by the game
    ];

    /// Returns the vtable offset of the function that is called on the object in rcx.
    fn called_function(img: &Image<'_>, address: u64) -> Option<u32> {
        let code = img.memory.range_from(address..).ok()?;
        let code = &code[..code.len().min(96)];
        let mut vtable = None;
        let mut function = None;
        let mut branches = vec![];

        for inst in Decoder::with_ip(64, code, address, DecoderOptions::NONE)
            .iter()
            .take(16)
        {
            let to = inst.op0_register();
            match inst.code() {
                Code::Call_rm64 | Code::Jmp_rm64 => {
                    let target = match inst.op0_kind() {
                        OpKind::Memory if vtable == Some(inst.memory_base()) => {
                            return Some(inst.memory_displacement32());
                        }
                        // Control flow guard calls the function in rax through a global.
                        OpKind::Memory if inst.memory_base() == Register::RIP => Register::RAX,
                        OpKind::Memory => return None,
                        _ => to,
                    };
                    return function
                        .filter(|(register, _)| *register == target)
                        .map(|(_, offset)| offset);
                }
                Code::Mov_r64_rm64
                    if vtable.is_none()
                        && inst.memory_base() == Register::RCX
                        && inst.memory_displacement32() == 0 =>
                {
                    vtable = Some(to);
                }
                Code::Mov_r64_rm64 if vtable == Some(inst.memory_base()) => {
                    function = Some((to, inst.memory_displacement32()));
                }
                // Something else is in rcx now.
                _ if vtable.is_none()
                    && to.full_register() == Register::RCX
                    && !matches!(inst.mnemonic(), Mnemonic::Cmp | Mnemonic::Test) =>
                {
                    return None;
                }
                _ => {}
            }
            match inst.flow_control() {
                FlowControl::ConditionalBranch => branches.push(inst.near_branch_target()),
                // The next instruction is only reached if an earlier branch goes there.
                FlowControl::Return | FlowControl::UnconditionalBranch
                    if branches.contains(&inst.next_ip()) => {}
                FlowControl::Call
                | FlowControl::Return
                | FlowControl::Interrupt
                | FlowControl::UnconditionalBranch => return None,
                _ => {}
            }
        }
        None
    }

    /// Checks that the functions called through a global are the ones FMemory calls on GMalloc.
    fn is_malloc(functions: &HashMap<u32, usize>) -> bool {
        let count = |offset: &u32| functions.get(offset).copied().unwrap_or(0);
        let total = functions.values().sum::<usize>();

        // The first two functions are the destructor and Exec, which are hardly ever called on GMalloc.
        // The console manager is called in similar places, but its first two functions are common.
        [0, 8]
            .iter()
            .all(|offset| count(offset) <= 1 + total / 1000)
            && LAYOUTS.iter().any(|layout| {
                layout.iter().all(|offset| count(offset) > 0)
                    && layout.iter().map(count).sum::<usize>() * 4 >= total
            })
    }

    let (patterns, swaps, loads) = join!(
        ctx.resolve(GMallocPatterns::resolver()),
        // lock cmpxchg [rip + x], r64
        // FMemory::EnablePurgatoryTests and FMemory::EnablePoisonTests replace GMalloc this way.
        // The first one exists since 4.12.
        ctx.scan(Pattern::new("f0 01001?00 0f b1 00???101 | ?? ?? ?? ??").unwrap()),
        // mov rcx, [rip + x]
        ctx.scan(Pattern::new("48 8b 0d | ?? ?? ?? ??").unwrap()),
    );

    let patterns = patterns.map(|r| r.0).ok();
    let img = ctx.image();
    let check = |candidates: Vec<u64>| {
        let mut candidates: HashMap<u64, HashMap<u32, usize>> = candidates
            .into_iter()
            .map(|global| (global, Default::default()))
            .collect();
        for load in &loads {
            if let Ok(global) = img.memory.rip4(*load)
                && let Some(functions) = candidates.get_mut(&global)
                && let Some(function) = called_function(img, load + 4)
            {
                *functions.entry(function).or_default() += 1;
            }
        }
        candidates
            .into_iter()
            .filter(|(_, functions)| is_malloc(functions))
            .map(|(global, _)| global)
            .collect_vec()
    };

    let mut found = check(
        swaps
            .iter()
            .filter_map(|swap| img.memory.rip4(*swap).ok())
            .chain(patterns)
            .collect(),
    );
    if found.is_empty() {
        let string = ctx.resolve(GMallocString::resolver()).await?.0;
        found = check(vec![string]);
        // The game may have changed FMalloc, but then both methods have to agree.
        if found.is_empty() && patterns == Some(string) {
            found.push(string);
        }
    }
    Ok(Self(ensure_one(found)?))
});

impl_resolver_singleton!(ElfImage, GMalloc, |ctx| async {
    //eprintln!("GMalloc Scan Start!");
    let (patterns, strings) = join!(
        ctx.resolve(GMallocPatterns::resolver()),
        ctx.resolve(GMallocString::resolver()),
    );
    Ok(Self(patterns.map(|r| r.0).or(strings.map(|r| r.0))?))
});

#[derive(Debug, PartialEq)]
#[cfg_attr(
    feature = "serde-resolvers",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct GMallocPatterns(pub u64);
impl_resolver_singleton!(all, GMallocPatterns, |ctx| async {
    let patterns = [
        "48 ?? ?? f0 ?? 0f b1 ?? | ?? ?? ?? ?? 74 ?? ?? 85 ?? 74 ?? ?? 8b", // Purgatory
        "eb 03 ?? 8b ?? 48 8b ?? f0 ?? 0f b1 ?? | ?? ?? ?? ?? 74 ?? ?? 85 ?? 74 ?? ?? 8b", // Purg_notX
        "e8 ?? ?? ?? ?? 48 8b ?? f0 ?? 0f b1 ?? | ?? ?? ?? ?? 74 ?? ?? 85 ?? 74 ?? ?? 8b", // Purg_withX
        "48 85 C9 74 2E 53 48 83 EC 20 48 8B D9 48 8B ?? | ?? ?? ?? ?? 48 85 C9",          // A
        "75 ?? E8 ?? ?? ?? ?? 48 8b 0d | ?? ?? ?? ?? 48 8b ?? 48 ?? ?? ff 50 ?? 48 83 c4 ?? ?? c3", // bnew1
        "48 85 C9 74 ?? 4C 8B 05 | ?? ?? ?? ?? 4D 85 C0 0F 84", // altshort
        "48 ?? ?? ?? ?? ?? ?? e8 ?? ?? ?? ?? 48 8b 0d | ?? ?? ?? ?? 48 8b 01 ff 50 ?? 84 c0 75 ?? b9 38 00 00 00", // gcreatemallocshort
        "84 C0 75 ?? B9 38 00 00 00 ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? 48 85 c0 74 ?? 48 8b 0d | ?? ?? ?? ?? 48 8d 05 ?? ?? ?? ?? 48 89", // gcreatemallocmiddle
        "ff 15 ?? ?? ?? ?? 48 8b 5c 24 ?? 48 89 3d | ?? ?? ?? ?? 48 8b 7c 24 20 48 83 c4 28 c3", // gcreatemallocend
        "48 89 ?? f0 ?? 0f b1 ?? | ?? ?? ?? ?? 48 39 ?? 74 ?? 48 8b 1d", // clang1
        "48 89 ?? f0 ?? 0f b1 ?? | ?? ?? ?? ?? 48 39 ?? 75 ?? 48 83 c4", // clang2
        "48 89 5C 24 08 57 48 83 EC 20 48 8B F9 ?? ?? ?? ?? ?? ?? ?? ?? ?? 48 85 C9 75 ?? E8 ?? ?? ?? FF 48 8B 0D | ?? ?? ?? ?? ?? 8B ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? 48 ?? ?? ?? ?? 48",
        "48 89 5C 24 08 57 48 83 EC ?? 48 83 3D ?? ?? ?? ?? 00 8B DA 48 8B F9 75 07 E8 ?? ?? ?? FF EB 07 33 C9 E8 ?? ?? ?? FF 48 8B 0D | ?? ?? ?? ?? 44 8B C3 48 8B D7 48 8B 01 FF 50 10 80 3D ?? ?? ?? ?? 00 48 8B D8 75 ?? 48 8B 05 ?? ?? ?? ?? 48 85 C0 75 05 E8 ?? ?? ?? FF ?? 44 24 ?? 01",
        "48 89 5C 24 08 57 48 83 EC 20 48 8B F9 8B DA 48 8B 0D | ?? ?? ?? ?? 48 85 C9 75 2E 65 48 8B 04 25 58 00 00 00 44 8B 05 ?? ?? ?? ?? BA 18 00 00 00 4E 8B 04 C0 42 8B 04 02 39 05 ?? ?? ?? ?? 7E 09 EB 1E 48 8B 0D ?? ?? ?? ?? 48 8B 01 44 8B C3 48 8B D7 48 8B 5C 24 30 48 83 C4 20 5F 48 FF 60 10 48 8D 0D",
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
pub struct GMallocString(pub u64);
impl_resolver_singleton!(collect, GMallocString);

impl_resolver_singleton!(PEImage, GMallocString, |ctx| async {
    use crate::Image;
    use iced_x86::FlowControl;
    use std::collections::HashSet;

    let strings = ctx.scan(util::utf16_pattern("DeleteFile %s\0")).await;
    let refs = util::scan_xrefs(ctx, &strings).await;

    let fns = util::root_functions(ctx, &refs)?;

    fn find_global(
        img: &Image<'_>,
        f: u64,
        depth: usize,
        searched: &mut HashSet<u64>,
    ) -> Result<Option<u64>> {
        searched.insert(f);

        //println!("searching {f:x?}");

        let mut mov_rcx = None;
        let mut possible_gmalloc = vec![];
        let mut calls = vec![];

        disassemble(img, f, |inst| {
            let cur = inst.ip();
            if !(f..f + 1000).contains(&cur)
                && Some(f) != img.get_root_function(cur)?.map(|f| f.range.start)
            {
                //println!("bailing at {:x}", inst.ip());
                return Ok(Control::Break);
            }

            if inst.code() == Code::Cmp_rm64_imm8
                && inst.memory_base() == Register::RIP
                && inst.op0_kind() == OpKind::Memory
                && inst.op1_kind() == OpKind::Immediate8to64
                && inst.immediate8() == 0
            {
                possible_gmalloc.push(inst.ip_rel_memory_address());
            }

            if inst.code() == Code::Test_rm64_r64
                && inst.op0_register() == Register::RCX
                && inst.op1_register() == Register::RCX
                && let Some(mov_rcx) = mov_rcx
            {
                possible_gmalloc.push(mov_rcx);
            }

            if inst.code() == Code::Mov_r64_rm64
                && inst.memory_base() == Register::RIP
                && inst.op0_register() == Register::RCX
            {
                /*
                println!(
                    "{depth} {:x} {:x} {:x?}",
                    inst.ip(),
                    inst.ip_rel_memory_address(),
                    inst
                );
                */
                mov_rcx = Some(inst.ip_rel_memory_address());
            } else {
                mov_rcx = None;
            }

            match inst.flow_control() {
                FlowControl::Call
                | FlowControl::ConditionalBranch
                | FlowControl::UnconditionalBranch => {
                    let call = inst.near_branch_target();
                    //println!("{:x} {:x}", inst.ip(), call);
                    if Some(f) != img.get_root_function(call)?.map(|f| f.range.start) {
                        calls.push(call);
                    }
                }
                _ => {}
            }

            Ok(Control::Continue)
        })?;

        if let [gmalloc] = possible_gmalloc.as_slice() {
            Ok(Some(*gmalloc))
        } else {
            if depth > 0 {
                for call in calls.iter().rev() {
                    if !searched.contains(call) {
                        let res = find_global(img, *call, depth - 1, searched)?;
                        if res.is_some() {
                            return Ok(res);
                        }
                    }
                }
            }
            Ok(None)
        }
    }

    let fns = fns
        .into_iter()
        .map(|f| find_global(ctx.image(), f, 3, &mut Default::default()))
        .flatten_ok();

    Ok(Self(try_ensure_one(fns)?))
});

impl_resolver_singleton!(ElfImage, GMallocString, |ctx| async {
    use futures::try_join;
    use std::ops::Range;

    //eprintln!("GMalloc String Scan");
    let string_xref_used_by = |pattern: &'static str| async {
        let strings = ctx.scan(util::utf8_pattern(pattern)).await;
        //eprintln!("Found /proc/meminfo @ {:?} ", strings);
        let refs = util::scan_xrefs(ctx, &strings).await;
        //eprintln!("Found {} refs", refs.len());

        let fns = util::root_functions(ctx, &refs)?;
        //eprintln!("Found related functions @ {:?}", fns);

        Result::<Vec<_>>::Ok(util::scan_xcalls(ctx, &fns).await)
    };

    let find_string_pattern1 = || async { string_xref_used_by("/proc/meminfo\0").await };

    let find_string_pattern2 = || async {
        let fns2 = string_xref_used_by("Refusing to run with the root privileges.\n\0").await?;
        //eprintln!("Found {} xcall fns2 @ {:?}", fns2.len(), fns2);
        let fns2 = fns2.iter().map(|&x| x..(x + 24)).collect_vec();
        // another possible address for FMemory::GCreateMalloc
        Result::<Vec<Range<_>>>::Ok(fns2)
    };

    let (fns, fns2) = try_join!(find_string_pattern1(), find_string_pattern2())?;

    let fns = fns
        .into_iter()
        .filter(|x| fns2.iter().any(|y| y.contains(x)))
        .map(|f| -> Result<Option<u64>> {
            let mut possible_gmalloc = vec![];
            // eprintln!("disassemble @ {}", f);
            disassemble(ctx.image(), f, |inst| {
                let cur = inst.ip();
                if !(f..f + 20).contains(&cur) {
                    return Ok(Control::Break);
                }

                // find mov rdi
                if inst.code() == Code::Mov_r64_rm64
                    && inst.memory_base() == Register::RIP
                    && inst.op0_kind() == OpKind::Register
                    && inst.op1_kind() == OpKind::Memory
                {
                    // eprintln!("Found one possible gmlaaoc @ {:#08X}", inst.ip_rel_memory_address() as usize);
                    possible_gmalloc.push(inst.ip_rel_memory_address());
                }
                Ok(Control::Continue)
            })?;
            Ok(
                (possible_gmalloc.len() == 2 && possible_gmalloc[0] == possible_gmalloc[1])
                    .then_some(possible_gmalloc[0]),
            )
        })
        .flatten_ok();

    Ok(Self(try_ensure_one(fns)?))
});

// pattern Linux
// string -> "MemAvailable:" -> func FUnixPlatformMemory::GetStats() -> FMemory::GCreateMalloc
/*
        06b602dc e8  5f  e7       CALL       FUN_06cdea40                                     undefined FUN_06cdea40() <- fn2
                 17  00
        06b602e1 48  89  05       MOV        qword ptr [GMalloc ],RAX
                 10  05  e8
                 04
        06b602e8 48  8d  7c       LEA        RDI => local_88 ,[RSP  + 0x10 ]
                 24  10
        06b602ed e8  9e  f7       CALL       FUnixPlatformMemory::GetStats                    undefined GetStats() <- fn1
                 17  00
        06b602f2 48  8b  3d       MOV        RDI ,qword ptr [GMalloc ]
                 ff  04  e8
                 04
        06b602f9 e8  a2  bf       CALL       FUN_06b1c2a0                                     undefined FUN_06b1c2a0()
                 fb  ff
        06b602fe 48  8b  3d       MOV        RDI ,qword ptr [GMalloc ]
                 f3  04  e8
                 04
        06b60305 48  8b  07       MOV        RAX ,qword ptr [RDI ]
        06b60308 ff  90  88       CALL       qword ptr [RAX  + 0x88 ]
                 00  00  00
        06b6030e 84  c0           TEST       AL ,AL

*/
