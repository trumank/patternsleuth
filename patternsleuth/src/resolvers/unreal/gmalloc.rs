use std::{collections::HashMap, fmt::Debug};

use futures::{future::join_all, join};
use iced_x86::{Code, Decoder, DecoderOptions, FlowControl, Mnemonic, OpKind, Register};
use itertools::Itertools;
use patternsleuth_scanner::Pattern;

use crate::{
    Image, MemoryTrait,
    disassemble::{Control, disassemble},
    resolvers::{
        AsyncContext, Result, ensure_one, impl_resolver_singleton, try_ensure_one, unreal::util,
    },
};

#[derive(Debug, PartialEq)]
#[cfg_attr(
    feature = "serde-resolvers",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct GMalloc(pub u64);
impl_resolver_singleton!(collect, GMalloc);

impl_resolver_singleton!(PEImage, GMalloc, |ctx| async {
    let (patterns, swaps, loads) = join!(
        scan_patterns(ctx),
        // lock cmpxchg [rip + x], r64
        // FMemory::EnablePurgatoryTests and FMemory::EnablePoisonTests replace GMalloc this way.
        // The first one exists since 4.12.
        ctx.scan(Pattern::new("f0 01001?00 0f b1 00???101 | ?? ?? ?? ??").unwrap()),
        // mov rcx, [rip + x]
        ctx.scan(Pattern::new("48 8b 0d | ?? ?? ?? ??").unwrap()),
    );

    let img = ctx.image();
    let check = |candidates: Vec<u64>| {
        let mut candidates: HashMap<u64, HashMap<u32, usize>> = candidates
            .into_iter()
            .map(|global| (global, Default::default()))
            .collect();
        for load in &loads {
            if let Ok(global) = img.memory.rip4(*load)
                && let Some(functions) = candidates.get_mut(&global)
                && let Some(function) = called_function(img, load + 4, Register::RCX)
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
            .chain(patterns.iter().copied())
            .collect(),
    );
    if found.is_empty() {
        let string = ctx.resolve(GMallocString::resolver()).await?.0;
        found = check(vec![string]);
        // Without enough calls to tell, both methods have to agree.
        if found.is_empty() && patterns.contains(&string) {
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
    if let Ok(found) = patterns.map(|r| r.0).or(strings.map(|r| r.0)) {
        return Ok(Self(found));
    }

    // Up to 4.8 the only sign is that GMalloc is created on first use in many places.
    //   cmp [GMalloc], 0    or    mov rdi, [GMalloc]
    //                             test rdi, rdi
    //   jne ...
    //   call FMemory::GCreateMalloc
    let (compares, tests, loads) = join!(
        ctx.scan(Pattern::new("48 83 3d | ?? ?? ?? ?? 00 75 ?? e8").unwrap()),
        ctx.scan(Pattern::new("48 8b 3d | ?? ?? ?? ?? 48 85 ff 75 ?? e8").unwrap()),
        ctx.scan(Pattern::new("48 8b 3d | ?? ?? ?? ??").unwrap()),
    );
    let img = ctx.image();
    let globals = compares
        .into_iter()
        // the comparison ends with an immediate
        .map(|address| Ok(img.memory.rip4(address)? + 1))
        .chain(tests.into_iter().map(|a| Ok(img.memory.rip4(a)?)))
        .collect::<Result<Vec<_>>>()?;
    let mut functions = HashMap::<_, HashMap<_, usize>>::new();
    for load in loads {
        if let Ok(global) = img.memory.rip4(load)
            && let Some(function) = called_function(img, load + 4, Register::RDI)
        {
            *functions
                .entry(global)
                .or_default()
                .entry(function)
                .or_default() += 1;
        }
    }
    let found = globals
        .into_iter()
        .counts()
        .into_iter()
        .filter(|(global, count)| *count >= 500 && functions.get(global).is_some_and(is_malloc))
        .map(|(global, _)| global);
    Ok(Self(ensure_one(found)?))
});

/// Returns the vtable offset of the function that is called on the object in `this`.
fn called_function(img: &Image<'_>, address: u64, this: Register) -> Option<u32> {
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
                    && inst.memory_base() == this
                    && inst.memory_displacement32() == 0 =>
            {
                vtable = Some(to);
            }
            Code::Mov_r64_rm64 if vtable == Some(inst.memory_base()) => {
                function = Some((to, inst.memory_displacement32()));
            }
            // Something else is in the register now.
            _ if vtable.is_none()
                && to.full_register() == this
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

/// Checks that the functions called through a global are like the ones FMemory calls on GMalloc.
/// Their positions are not checked because games can add functions to FMalloc.
fn is_malloc(functions: &HashMap<u32, usize>) -> bool {
    let count = |offset: &u32| functions.get(offset).copied().unwrap_or(0);
    let total = functions.values().sum::<usize>();

    // FMemory calls Malloc, Realloc, Free and several others.
    // The wrong globals that the scans find have 4 at most.
    functions.len() > 4
        // The first two functions are the destructor and Exec, which are hardly ever called on GMalloc.
        // The console manager is called in similar places, but its first two functions are common.
        && [0, 8]
            .iter()
            .all(|offset| count(offset) <= 1 + total / 1000)
}

#[derive(Debug, PartialEq)]
#[cfg_attr(
    feature = "serde-resolvers",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct GMallocPatterns(pub u64);
impl_resolver_singleton!(all, GMallocPatterns, |ctx| async {
    Ok(Self(ensure_one(scan_patterns(ctx).await)?))
});

/// Every global that one of the patterns finds
async fn scan_patterns(ctx: &AsyncContext<'_>) -> Vec<u64> {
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

    join_all(patterns.iter().map(|p| ctx.scan(Pattern::new(p).unwrap())))
        .await
        .iter()
        .flatten()
        .filter_map(|a| ctx.image().memory.rip4(*a).ok())
        .collect()
}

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

// FMemory::GCreateMalloc() stores the result of FUnixPlatformMemory::BaseAllocator() in GMalloc
impl_resolver_singleton!(ElfImage, GMallocString, |ctx| async {
    let strings = ctx
        .scan(util::utf8_pattern(
            "Refusing to run with the root privileges.\n\0",
        ))
        .await;
    let refs = util::scan_xrefs(ctx, &strings).await;
    let base_allocator = util::root_functions(ctx, &refs)?;
    let calls = util::scan_xcalls(ctx, &base_allocator).await;

    let stores = calls.into_iter().map(|call| -> Result<Option<u64>> {
        let mut store = None;
        disassemble(ctx.image(), call, |inst| {
            if !(call..call + 24).contains(&inst.ip()) {
                return Ok(Control::Break);
            }
            if inst.code() == Code::Mov_rm64_r64
                && inst.is_ip_rel_memory_operand()
                && inst.op1_register() == Register::RAX
            {
                store = Some(inst.ip_rel_memory_address());
                return Ok(Control::Break);
            }
            Ok(Control::Continue)
        })?;
        Ok(store)
    });

    Ok(Self(try_ensure_one(stores.flatten_ok())?))
});
