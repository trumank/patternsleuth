use std::{collections::HashMap, fmt::Debug, str::FromStr};

use futures::{future::join_all, join};
use iced_x86::{Decoder, DecoderOptions, Instruction};
use patternsleuth_scanner::Pattern;

use crate::{
    Addressable, Image, MemoryTrait,
    resolvers::{
        ResolveError, Result, bail_out, ensure_one, impl_resolver, impl_resolver_singleton,
        try_ensure_one,
    },
};

/// public: void __cdecl UObject::SkipFunction(struct FFrame &, void *const, class UFunction *)
#[derive(Debug, PartialEq)]
#[cfg_attr(
    feature = "serde-resolvers",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct UObjectSkipFunction(pub u64);
impl_resolver_singleton!(all, UObjectSkipFunction, |ctx| async {
    let patterns = [
        "40 55 41 54 41 55 41 56 41 57 48 83 EC 30 48 8D 6C 24 20 48 89 5D 40 48 89 75 48 48 89 7D 50 48 8B 05 ?? ?? ?? ?? 48 33 C5 48 89 45 00 ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? 4D 8B ?? ?? 8B ?? 85 ?? 75 05 41 8B FC EB ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? 48 ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? 48 ?? E0",
        "40 55 41 54 41 55 41 56 41 57 48 83 EC ?? 48 8D 6C 24 ?? 48 89 5D 40 48 89 75 48 48 89 7D 50 48 8B 05 ?? ?? ?? ?? 48 33 C5 48 89 45 00 ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? 75 05 41 8B FC EB",
        "40 55 53 56 57 41 54 41 55 41 56 41 57 48 83 EC ?? 48 8D 6C 24 ?? 48 8B 05 ?? ?? ?? ?? 48 33 C5 48 89 45 00 ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? 75 05 41 8B FC EB",
        // linux
        "55 01001??? 89 e5 01000??? 57 01000??? 56 01000??? 55 01000??? 54 53 50 01001??? 89 cf 01001??? 89 d6 01001??? 89 f3 01001??? 63 51 58 01001??? 85 d2 74 ??  01001??? 63 67 5c 01001??? 83 fc 10 7f ?? 01001??? 89 e4 01001??? 8d 42 1e 01001??? 83 e0 f0 01001??? 29 c4 01001??? 89 e4 eb ??",
    ];

    let res = join_all(patterns.iter().map(|p| ctx.scan(Pattern::new(p).unwrap()))).await;

    Ok(UObjectSkipFunction(ensure_one(res.into_iter().flatten())?))
});

// GNatives
#[derive(Debug, PartialEq)]
#[cfg_attr(
    feature = "serde-resolvers",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct GNatives(pub u64);
impl_resolver_singleton!(collect, GNatives);

impl_resolver_singleton!(PEImage, GNatives, |ctx| async {
    let (patterns, via_skip, via_step, via_dispatch) = join!(
        ctx.resolve(GNativesPatterns::resolver()),
        ctx.resolve(GNativesViaSkipFunction::resolver()),
        ctx.resolve(GNativesViaFFrameStep::resolver()),
        ctx.resolve(GNativesViaDispatch::resolver()),
    );

    Ok(Self(*ensure_one(
        [
            patterns.map(|r| r.0),
            via_skip.map(|r| r.0),
            via_step.map(|r| r.0),
            via_dispatch.map(|r| r.0),
        ]
        .iter()
        .filter_map(|r| r.as_ref().ok()),
    )?))
});

impl_resolver_singleton!(ElfImage, GNatives, |ctx| async {
    // The function that reads the table is different in every version, the calls through it are not.
    if let Ok(table) = ctx.resolve(GNativesViaDispatch::resolver()).await {
        return Ok(Self(table.0));
    }
    ctx.resolve(GNativesViaSkipFunction::resolver())
        .await
        .map(|r| Self(r.0))
});

#[derive(Debug, PartialEq)]
#[cfg_attr(
    feature = "serde-resolvers",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct GNativesPatterns(pub u64);
impl_resolver_singleton!(collect, GNativesPatterns);

impl_resolver_singleton!(PEImage, GNativesPatterns, |ctx| async {
    let patterns = [
        "80 3D ?? ?? ?? ?? 00 48 8D 15 ?? ?? ?? ?? 75 ?? C6 05 ?? ?? ?? ?? 01 48 8D 05 | ?? ?? ?? ?? B9",
    ];

    let res = join_all(patterns.iter().map(|p| ctx.scan(Pattern::new(p).unwrap()))).await;

    Ok(Self(try_ensure_one(res.iter().flatten().map(
        |a| -> Result<_> { Ok(ctx.image().memory.rip4(*a)?) },
    ))?))
});

impl_resolver_singleton!(ElfImage, GNativesPatterns, |_ctx| async {
    bail_out!("GNativesPatterns not implemented for Linux");
});

// Skip-function-based resolver
#[derive(Debug, PartialEq)]
#[cfg_attr(
    feature = "serde-resolvers",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct GNativesViaSkipFunction(pub u64);
impl_resolver_singleton!(collect, GNativesViaSkipFunction);

impl_resolver_singleton!(PEImage, GNativesViaSkipFunction, |ctx| async {
    use iced_x86::{Code, Register};

    let skip_function = ctx.resolve(UObjectSkipFunction::resolver()).await?;
    let bytes = ctx.image().memory.range_from(skip_function.0..)?;

    let mut decoder = Decoder::with_ip(
        64,
        &bytes[0..bytes.len().min(500)],
        skip_function.0,
        DecoderOptions::NONE,
    );

    // TODO recursive decode candidate
    let mut tables = HashMap::new();
    let mut instruction = Instruction::default();
    while decoder.can_decode() {
        decoder.decode_out(&mut instruction);
        if instruction.code() == Code::Lea_r64_m && instruction.memory_base() == Register::RIP {
            tables.insert(
                instruction.op0_register(),
                instruction.memory_displacement64(),
            );
        }
        // The function pointer is either called directly or loaded first.
        if (instruction.is_call_near_indirect() || instruction.code() == Code::Mov_r64_rm64)
            && instruction.memory_index_scale() == 8
            && let Some(table) = tables.get(&instruction.memory_base())
        {
            return Ok(Self(*table));
        }
    }

    bail_out!("failed to find function pointer read from a table");
});

impl_resolver_singleton!(ElfImage, GNativesViaSkipFunction, |ctx| async {
    let skip_function = ctx.resolve(UObjectSkipFunction::resolver()).await?;
    let bytes = ctx.image().memory.range_from(skip_function.0..)?;

    let mut decoder = Decoder::with_ip(
        64,
        &bytes[0..bytes.len().min(500)],
        skip_function.0,
        DecoderOptions::NONE,
    );

    let mut instruction = Instruction::default();
    while decoder.can_decode() {
        decoder.decode_out(&mut instruction);
        if instruction.is_call_near_indirect() && instruction.memory_index_scale() == 8 {
            return Ok(Self(instruction.memory_displacement64()));
        }
    }

    bail_out!("failed to find call instruction");
});

// Dispatch-based resolver
#[derive(Debug, PartialEq)]
#[cfg_attr(
    feature = "serde-resolvers",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct GNativesViaDispatch(pub u64);
impl_resolver_singleton!(collect, GNativesViaDispatch);

impl_resolver_singleton!(PEImage, GNativesViaDispatch, |ctx| async {
    // All orders of `*Code` and `Code++` that the compilers emit, where Code is at 0x20 in FFrame.
    let patterns = [
        "0F B6 00?????? 01001??? 8D 01?????? 01 01001??? 89 01?????? 20",
        "0F B6 00?????? 01001??? FF 11000??? 01001??? 89 01?????? 20",
        "0F B6 00?????? 01001??? 8D 01?????? 01 ?? ?? ?? 01001??? 89 01?????? 20",
        "0F B6 00?????? 01001??? FF 11000??? ?? ?? ?? 01001??? 89 01?????? 20",
        "0F B6 00?????? ?? ?? ?? 01001??? 8D 01?????? 01 01001??? 89 01?????? 20",
        "0F B6 00?????? ?? ?? ?? 01001??? FF 11000??? 01001??? 89 01?????? 20",
        "01001??? 8D 01?????? 01 01001??? 89 01?????? 20 0F B6 00??????",
        "01001??? 8D 01?????? 01 01001??? 89 01?????? 20 0100???? 0F B6 00??????",
    ];

    let res = join_all(patterns.iter().map(|p| ctx.scan(Pattern::new(p).unwrap()))).await;

    let mut tables = HashMap::<u64, usize>::new();
    for address in res.into_iter().flatten() {
        if let Some(table) = opcode_dispatch_table(ctx.image(), address) {
            *tables.entry(table).or_default() += 1;
        }
    }

    // FFrame::Step is inlined all over ScriptCore.cpp, while GCasts is only used by the cast opcodes.
    let Some((table, uses)) = tables.iter().max_by_key(|(_, uses)| **uses) else {
        bail_out!("found no opcode dispatch");
    };
    let others = tables.values().sum::<usize>() - uses;
    if *uses < 5 || others * 4 > *uses {
        bail_out!(format!(
            "best table has {uses} opcode dispatches and others have {others}"
        ));
    }

    Ok(Self(*table))
});

impl_resolver_singleton!(ElfImage, GNativesViaDispatch, |ctx| async {
    // call [rax*8 + GNatives]
    let calls = ctx
        .scan(Pattern::new("ff 14 c5 | ?? ?? ?? ??").unwrap())
        .await;

    let mut tables = HashMap::<u64, usize>::new();
    for address in calls {
        // The opcode is loaded with `movzx eax, byte [rax]` shortly before the call.
        let memory = &ctx.image().memory;
        let before = memory.range(address - 0x18..address)?;
        if before.windows(3).any(|b| b == [0x0f, 0xb6, 0x00]) {
            *tables.entry(memory.u32_le(address)? as u64).or_default() += 1;
        }
    }

    // Older versions store member function pointers, which take 16 bytes.
    //   movzx eax, byte [rax]
    //   shl rax, 4
    //   mov rcx, [rax + GNatives]
    let loads = ctx
        .scan(
            Pattern::new("0f b6 00?????? 48 c1 11100??? 04 48 8b 10?????? | ?? ?? ?? ??").unwrap(),
        )
        .await;
    for address in loads {
        let table = ctx.image().memory.u32_le(address)?;
        *tables.entry(table as u64).or_default() += 1;
    }

    let Some((table, uses)) = tables.iter().max_by_key(|(_, uses)| **uses) else {
        bail_out!("found no opcode dispatch");
    };
    let others = tables.values().sum::<usize>() - uses;
    if *uses < 5 || others * 4 > *uses {
        bail_out!(format!(
            "best table has {uses} opcode dispatches and others have {others}"
        ));
    }

    Ok(Self(*table))
});

/// Returns the table that an inlined FFrame::Step goes through, given an address where it advances Code.
fn opcode_dispatch_table(image: &Image<'_>, address: u64) -> Option<u64> {
    const LOOKBACK: usize = 0x40;

    let before = image
        .memory
        .range(address.checked_sub(LOOKBACK as u64)?..address)
        .ok()?;

    // The address may be after a REX prefix, and the table may be loaded before it.
    let is_table_load = |back: &usize| {
        matches!(
            before[LOOKBACK - back..],
            [0x48 | 0x4C, 0x8D, modrm, ..] if modrm & 0xC7 == 0x05
        )
    };
    [0, 1]
        .into_iter()
        .chain((7..=LOOKBACK).filter(is_table_load))
        .find_map(|back| trace_opcode_dispatch(image, address - back as u64))
}

/// Follows `GNatives[*Code++](Context, *this, Result)` from `address` and returns the indexed table.
fn trace_opcode_dispatch(image: &Image<'_>, address: u64) -> Option<u64> {
    use iced_x86::{Code, FlowControl, MemorySize, Mnemonic, OpKind, Register};

    #[derive(Clone, Copy, Default)]
    struct Value {
        /// Address loaded by a RIP relative LEA
        table: Option<u64>,
        /// Byte loaded through a pointer
        is_opcode: bool,
        /// Pointer that was just advanced by one
        is_next_code: bool,
    }

    let bytes = image.memory.range(address..address + 0x60).ok()?;
    let mut regs = [Value::default(); 16];
    let mut code_stored = false;

    for inst in Decoder::with_ip(64, bytes, address, DecoderOptions::NONE) {
        let value = |reg: Register| {
            if reg.is_gpr() {
                regs[reg.full_register().number()]
            } else {
                Value::default()
            }
        };
        let plain_memory =
            |disp| inst.memory_index() == Register::None && inst.memory_displacement64() == disp;

        if inst.is_invalid()
            || matches!(
                inst.flow_control(),
                FlowControl::Return | FlowControl::UnconditionalBranch
            )
        {
            return None;
        }

        // GNatives[opcode]
        if inst.memory_index_scale() == 8
            && inst.memory_displacement64() == 0
            && value(inst.memory_index()).is_opcode
            && matches!(
                inst.code(),
                Code::Call_rm64 | Code::Jmp_rm64 | Code::Mov_r64_rm64
            )
        {
            return value(inst.memory_base()).table.filter(|_| code_stored);
        }

        match (inst.mnemonic(), inst.op0_kind()) {
            (Mnemonic::Mov, OpKind::Memory) if plain_memory(0x20) => {
                code_stored |= value(inst.op1_register()).is_next_code;
            }
            (Mnemonic::Cmp | Mnemonic::Test, _) => {}
            (mnemonic, OpKind::Register) if inst.op0_register().is_gpr() => {
                let new = match mnemonic {
                    Mnemonic::Mov if inst.op1_kind() == OpKind::Register => {
                        value(inst.op1_register())
                    }
                    Mnemonic::Lea if inst.memory_base() == Register::RIP => Value {
                        table: Some(inst.memory_displacement64()),
                        ..Default::default()
                    },
                    Mnemonic::Movzx => Value {
                        is_opcode: inst.memory_size() == MemorySize::UInt8 && plain_memory(0),
                        ..Default::default()
                    },
                    Mnemonic::Lea => Value {
                        is_next_code: plain_memory(1),
                        ..Default::default()
                    },
                    Mnemonic::Inc => Value {
                        is_next_code: true,
                        ..Default::default()
                    },
                    _ => Value::default(),
                };
                regs[inst.op0_register().full_register().number()] = new;
            }
            _ => {}
        }
    }
    None
}

// FFrame::Step-based resolver
#[derive(Debug, PartialEq)]
#[cfg_attr(
    feature = "serde-resolvers",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct GNativesViaFFrameStep(pub u64);
impl_resolver_singleton!(collect, GNativesViaFFrameStep);

impl_resolver_singleton!(PEImage, GNativesViaFFrameStep, |ctx| async {
    use iced_x86::{Code, Register};

    let step = ctx.resolve(FFrameStep::resolver()).await?;
    let bytes = ctx.image().memory.range_from(step.0..)?;

    let mut decoder = Decoder::with_ip(
        64,
        &bytes[0..bytes.len().min(0x40)],
        step.0,
        DecoderOptions::NONE,
    );

    let mut instruction = Instruction::default();
    while decoder.can_decode() {
        decoder.decode_out(&mut instruction);
        if instruction.code() == Code::Lea_r64_m && instruction.memory_base() == Register::RIP {
            return Ok(Self(instruction.memory_displacement64()));
        }
    }

    bail_out!("failed to find LEA instruction");
});

impl_resolver_singleton!(ElfImage, GNativesViaFFrameStep, |_ctx| async {
    bail_out!("GNativesViaFFrameStep not implemented for Linux");
});

/// public: void __cdecl FFrame::Step(class UObject *, void *const)
#[derive(Debug, PartialEq)]
#[cfg_attr(
    feature = "serde-resolvers",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct FFrameStep(pub u64);
impl_resolver_singleton!(all, FFrameStep, |ctx| async {
    let patterns = [
        "48 8B 41 20 4C 8B D2 48 8B D1 44 0F B6 08 48 FF C0 48 89 41 20 41 8B C1 4C 8D 0D ?? ?? ?? ?? 49 8B CA 49 FF 24 C1",
        // control flow guard
        "48 8B 41 20 4C 8B D2 48 8B D1 44 0F B6 08 48 FF C0 48 89 41 20 41 8B C1 4C 8D 0D ?? ?? ?? ?? 49 8B CA 4D 8B 0C C1 49 FF E1",
        // clang
        "48 89 C8 48 8B 49 20 4C 8D 49 01 4C 89 48 20 0F B6 09 4C 8D 0D ?? ?? ?? ?? 4D 8B 0C C9 48 89 D1 48 89 C2 49 FF E1",
        // linux
        "01001??? 89 f8 01001??? 8b 4f 20 01001??? 8d 79 01 01001??? 89 78 20 0f b6 09 01001??? 8b 0c ?????101 ?? ?? ?? ?? 01001??? 89 f7 01001??? 89 c6 ff e1",
    ];

    let res = join_all(patterns.iter().map(|p| ctx.scan(Pattern::new(p).unwrap()))).await;

    Ok(FFrameStep(ensure_one(res.into_iter().flatten())?))
});

/// public: void __cdecl FFrame::StepExplicitProperty(void *const, class FProperty *)
/// public: void __cdecl FFrame::StepExplicitProperty(void *const, class UProperty *)
#[derive(Debug, PartialEq)]
#[cfg_attr(
    feature = "serde-resolvers",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct FFrameStepExplicitProperty(pub u64);
impl_resolver_singleton!(all, FFrameStepExplicitProperty, |ctx| async {
    let patterns = [
        "41 8B 40 40 4D 8B C8 4C 8B D1 48 0F BA E0 08 73 ?? 48 8B ?? ?? ?? ?? 00 ?? ?? ?? ?? ?? ?? ?? 00 48 8B 40 10 4C 39 08 75 F7 48 8B 48 08 49 89 4A 38 ?? ?? ?? 40 ?? ?? ?? ?? ?? 4C ?? 41 ?? 49",
        "48 89 5C 24 ?? 48 89 ?? 24 ?? 57 48 83 EC 20 41 8B 40 40 49 8B D8 48 8B ?? 48 8B F9 48 0F BA E0 08 73 ?? 48 8B ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? 48 8B 40 10 48 39 18 75 F7 48 8B ?? 08 48 89 ?? 38 48",
        // linux
        "41 57 41 56 53 48 89 d3 49 89 ff f6 42 41 01 75 ?? 01001??? 89 f6 01001??? 8b 47 28 01001??? 63 4b 4c 01001??? 01 c1 01001??? 89 4f 38 01001??? 89 47 40 01001??? 8b 03 01001??? 89 df ff 90 88 00 00 00 84 c0 74 ?? 01001??? 8b 43 08 b9 00 00 00 24 23 48 10 01001??? 8b 7f 40 81 f9 00 00 00 04",
    ];

    let res = join_all(patterns.iter().map(|p| ctx.scan(Pattern::new(p).unwrap()))).await;

    Ok(FFrameStepExplicitProperty(ensure_one(
        res.into_iter().flatten(),
    )?))
});

/// public: static void __cdecl UKismetStringLibrary::execLen(class UObject *, struct FFrame &, void *const)
/// public: void __cdecl UKismetStringLibrary::execLen(struct FFrame &, void *const)
#[derive(Debug, PartialEq)]
#[cfg_attr(
    feature = "serde-resolvers",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct FFrameStepViaExec {
    pub step: u64,
    pub step_explicit_property: u64,
}
impl FromStr for FFrameStepViaExec {
    type Err = ResolveError;
    fn from_str(_s: &str) -> std::result::Result<Self, Self::Err> {
        Err(ResolveError::new_msg("unimplemented"))
    }
}
impl_resolver!(all, FFrameStepViaExec, |ctx| async {
    let patterns = [
        "48 89 5C 24 08 48 89 74 24 10 57 48 83 EC ?? 33 FF 33 C0 49 8B F0 48 8B DA 48 8B CA 48 89 7C 24 20 48 89 7C 24 28 48 39 42 20 74 10 48 8B 52 18 4C 8D 44 24 20 E8 [ ?? ?? ?? ?? ] EB 1C 4C 8B 82 80 00 00 00 49 8B 40 ?? 48 89 82 80 00 00 00 48 8D 54 24 20 E8 [ ?? ?? ?? ?? ] 48 8B 43 20 48 8D 4C 24 20 48 85 C0",
        "48 89 5C 24 08 48 89 74 24 10 57 48 83 EC ?? 33 FF 49 8B F0 48 8B DA 48 89 7C 24 20 48 ?? ?? ?? ?? ?? ?? ?? 48 39 7A 20 74 10 48 8B 52 18 4C 8D 44 24 20 E8 [ ?? ?? ?? ?? ] EB 1C 4C 8B 82 80 00 00 00 49 8B 40 ?? 48 89 82 80 00 00 00 48 8D 54 24 20 E8 [ ?? ?? ?? ?? ] 48 8B 43 20 48 8D 4C 24 20 48 85 C0 40 0F",
        "48 89 5C 24 08 48 89 74 24 10 57 48 83 EC 30 33 ?? 49 8B F0 48 89 ?? 24 20 48 8B ?? 48 89 ?? 24 28 E8 [ ?? ?? ?? ?? ] 48 8B ?? 48 39 ?? 20 74 10 48 8B ?? 18 4C 8D 44 24 20 E8 ?? ?? ?? ?? EB 1C 4C 8B ?? ?? 00 00 00 48 8D 54 24 20 49 8B 40 20 48 89 ?? ?? 00 00 00 E8 [ ?? ?? ?? ?? ] 48 8B ?? 20 48",
        "41 56 53 01001??? 83 ec 18 01001??? 89 d6 01001??? 89 f3 0f 57 c0 0f 29 04 ??100??? e8 ?? ?? ?? ?? 01001??? 83 7b 20 00 74 ?? 01001??? 8b 73 18 01001??? 89 e2 01001??? 89 df e8 [ ?? ?? ?? ?? ] eb ?? 01001??? 8b 93 88 00 00 00 01001??? 8b 42 20 01001??? 89 83 88 00 00 00 01001??? 89 e6 01001??? 89 df e8 [ ?? ?? ?? ?? ]",
    ];

    let res = join_all(
        patterns
            .iter()
            .map(|p| ctx.scan_tagged((), Pattern::new(p).unwrap())),
    )
    .await;

    ensure_one(
        res.into_iter()
            .flat_map(|(_, pattern, addresses)| -> Result<_> {
                try_ensure_one(addresses.iter().map(|a| -> Result<_> {
                    let caps = ctx.image().memory.captures(&pattern, *a)?.unwrap();
                    Ok(FFrameStepViaExec {
                        step: caps[0].rip(),
                        step_explicit_property: caps[1].rip(),
                    })
                }))
            }),
    )
});
