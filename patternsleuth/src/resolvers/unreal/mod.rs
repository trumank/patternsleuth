pub mod aes;
pub mod blueprint_library;
pub mod dispatch_begin_play;
pub mod engine_version;
pub mod fname;
pub mod ftext;
pub mod fuobject_hash_tables;
pub mod game_loop;
pub mod gengine;
pub mod gmalloc;
pub mod guobject_array;
pub mod kismet;
pub mod pak;
pub mod save_game;
pub mod static_construct_object;
pub mod static_find_object;
pub mod static_load_object;
pub mod uobject_conditional_post_load;

use std::{collections::HashSet, fmt::Debug};

use futures::future::join_all;
use iced_x86::FlowControl;
use itertools::Itertools;
use patternsleuth_scanner::Pattern;

use crate::{
    Image,
    disassemble::{Control, disassemble},
    resolvers::{Result, ensure_one, impl_resolver_singleton},
};

#[allow(unused)]
pub mod util {
    use crate::resolvers::AsyncContext;

    use super::*;

    #[derive(Debug, Clone, Copy)]
    pub struct Call {
        pub index: usize,
        pub ip: u64,
        pub callee: u64,
    }

    pub fn utf16(string: &str) -> Vec<u8> {
        string.encode_utf16().flat_map(u16::to_le_bytes).collect()
    }
    pub fn utf8_pattern(string: &str) -> Pattern {
        Pattern::from_bytes(string.as_bytes().to_vec()).unwrap()
    }
    pub fn utf16_pattern(string: &str) -> Pattern {
        Pattern::from_bytes(utf16(string)).unwrap()
    }
    pub fn utf32_pattern(string: &str) -> Pattern {
        let data = string.chars().flat_map(|c| u32::from(c).to_le_bytes());
        Pattern::from_bytes(data.collect()).unwrap()
    }
    pub fn is_elf(img: &Image<'_>) -> bool {
        match img.image_type {
            #[cfg(feature = "image-elf")]
            crate::image::ImageType::ElfImage(_) => true,
            #[cfg(feature = "image-pe")]
            crate::image::ImageType::PEImage(_) => false,
        }
    }
    /// Finds strings of `TCHAR`, which has 4 bytes on Linux up to 4.20 and 2 bytes everywhere else.
    pub async fn tchar_strings(
        ctx: &AsyncContext<'_>,
        strings: impl IntoIterator<Item = &str>,
    ) -> Vec<u64> {
        let is_elf = is_elf(ctx.image());
        join_all(strings.into_iter().flat_map(|s| {
            [
                Some(ctx.scan(utf16_pattern(s))),
                is_elf.then(|| ctx.scan(utf32_pattern(s))),
            ]
            .into_iter()
            .flatten()
        }))
        .await
        .concat()
    }
    pub async fn string_pattern(ctx: &AsyncContext<'_>, string: &str) -> Vec<u64> {
        join_all([utf16_pattern(string), utf8_pattern(string)].map(|p| ctx.scan(p)))
            .await
            .concat()
    }

    pub async fn scan_xrefs(
        ctx: &AsyncContext<'_>,
        addresses: impl IntoIterator<Item = &u64> + Copy,
    ) -> Vec<u64> {
        let refs_indirect = join_all(
            addresses
                .into_iter()
                .map(|s| ctx.scan(Pattern::from_bytes(u64::to_le_bytes(*s).into()).unwrap())),
        )
        .await;

        let refs = join_all(
            addresses
                .into_iter()
                .copied()
                .chain(refs_indirect.into_iter().flatten())
                .flat_map(|s| {
                    /// Every encoding of `lea r64, [rip+disp32]`
                    let mut scans = [
                        "48 8d 05", "48 8d 0d", "48 8d 15", "48 8d 1d", "48 8d 25", "48 8d 2d",
                        "48 8d 35", "48 8d 3d", "4c 8d 05", "4c 8d 0d", "4c 8d 15", "4c 8d 1d",
                        "4c 8d 25", "4c 8d 2d", "4c 8d 35", "4c 8d 3d",
                    ]
                    .iter()
                    .map(|lea| format!("{lea} X0x{s:X}"))
                    .collect::<Vec<_>>();
                    if TryInto::<u32>::try_into(s).is_ok() {
                        // mov reg, imm32 if address is 32 bit
                        scans.extend([
                            format!("b8 0x{s:X}"),
                            format!("b9 0x{s:X}"),
                            format!("ba 0x{s:X}"),
                            format!("bb 0x{s:X}"),
                            format!("bc 0x{s:X}"),
                            format!("bd 0x{s:X}"),
                            format!("be 0x{s:X}"),
                            format!("bf 0x{s:X}"),
                        ]);
                    }
                    scans
                })
                .map(|p| ctx.scan(Pattern::new(p).unwrap())),
        )
        .await;

        refs.into_iter().flatten().collect()
    }

    pub async fn scan_xcalls(
        ctx: &AsyncContext<'_>,
        addresses: impl IntoIterator<Item = &u64> + Copy,
    ) -> Vec<u64> {
        let refs_indirect = join_all(
            addresses
                .into_iter()
                .map(|s| ctx.scan(Pattern::from_bytes(u64::to_le_bytes(*s).into()).unwrap())),
        )
        .await;

        let refs = join_all(
            addresses
                .into_iter()
                .copied()
                .chain(refs_indirect.into_iter().flatten())
                .flat_map(|s| {
                    [
                        //ctx.scan(Pattern::new(format!("10111??? 0x{s:X}")).unwrap()), // mov reg, imm32
                        ctx.scan(Pattern::new(format!("e8 X0x{s:X}")).unwrap()),
                        ctx.scan(Pattern::new(format!("e9 X0x{s:X}")).unwrap()),
                    ]
                }),
        )
        .await;

        refs.into_iter().flatten().collect()
    }

    pub fn root_functions<'a, I>(ctx: &AsyncContext<'_>, addresses: I) -> Result<Vec<u64>>
    where
        I: IntoIterator<Item = &'a u64> + Copy,
    {
        Ok(addresses
            .into_iter()
            .map(|r| -> Result<_> { Ok(ctx.image().get_root_function(*r)?.map(|f| f.range.start)) })
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .flatten()
            .collect())
    }

    pub fn find_calls(img: &Image<'_>, f: u64) -> Result<Vec<Call>> {
        let mut calls = vec![];

        disassemble(img, f, |inst| {
            let cur = inst.ip();
            if Some(f) != img.get_root_function(cur)?.map(|f| f.range.start) {
                return Ok(Control::Break);
            }

            match inst.flow_control() {
                FlowControl::Call
                | FlowControl::ConditionalBranch
                | FlowControl::UnconditionalBranch => {
                    let call = inst.near_branch_target();
                    if Some(f) != img.get_root_function(call)?.map(|f| f.range.start) {
                        calls.push(Call {
                            index: 0,
                            ip: inst.ip(),
                            callee: call,
                        });
                    }
                }
                _ => {}
            }

            Ok(Control::Continue)
        })?;

        calls.sort_by_key(|c| c.ip);
        for (i, call) in calls.iter_mut().enumerate() {
            call.index = i;
        }
        Ok(calls)
    }

    pub fn find_path(
        img: &Image<'_>,
        f: u64,
        depth: usize,
        searched: &mut HashSet<u64>,
        path: &mut Vec<Call>,
        needle: u64,
    ) -> Result<Vec<String>> {
        searched.insert(f);

        let mut result = vec![];
        let mut calls = vec![];

        disassemble(img, f, |inst| {
            let cur = inst.ip();
            if !(f..f + 1000).contains(&cur)
                && Some(f) != img.get_root_function(cur)?.map(|f| f.range.start)
            {
                println!("bailing at {:x}", inst.ip());
                return Ok(Control::Break);
            }

            match inst.flow_control() {
                FlowControl::Call
                | FlowControl::ConditionalBranch
                | FlowControl::UnconditionalBranch => {
                    let call = inst.near_branch_target();
                    println!("{:x} {:x}", inst.ip(), call);
                    if Some(f) != img.get_root_function(call)?.map(|f| f.range.start) {
                        calls.push(Call {
                            index: 0, // unknown for now
                            ip: cur,
                            callee: call,
                        });
                    }
                }
                _ => {}
            }

            Ok(Control::Continue)
        })?;

        for (i, call) in calls.iter_mut().sorted_by_key(|c| c.ip).enumerate() {
            call.index = i;
            if !searched.contains(&call.callee) {
                path.push(*call);
                if call.callee == needle {
                    println!("{path:x?}");
                    result.push(format!("{path:x?}"));
                }
                if depth > 0 {
                    result.extend(find_path(
                        img,
                        call.callee,
                        depth - 1,
                        searched,
                        path,
                        needle,
                    )?);
                }
                path.pop();
            }
        }
        Ok(result)
    }
}

/// Finds inlined `IConsoleManager::Get()` calls whose result is used with the string loaded at `name_ref`.
/// Returns the address of `IConsoleManager::Singleton` and the function that is called if it is null.
/// With checks enabled this can also be the function that reports a failed check.
fn find_console_manager_get(img: &Image<'_>, name_ref: u64) -> Vec<(u64, u64)> {
    use crate::MemoryTrait;
    use iced_x86::{Code, Decoder, DecoderOptions, Register, RflagsBits};

    let decode = |address: u64| {
        let data = img.memory.range_from(address..).ok()?;
        Some(Decoder::with_ip(64, data, address, DecoderOptions::NONE))
    };

    let match_get = |start: u64| {
        let mut decoder = decode(start)?;
        let first = decoder.decode();
        if first.memory_base() != Register::RIP {
            return None;
        }
        let singleton = first.ip_rel_memory_address();
        let (register, mut compared) = match first.code() {
            Code::Mov_r64_rm64 => (first.op0_register(), false),
            Code::Mov_rm64_r64 => (first.op1_register(), false),
            Code::Cmp_rm64_imm8 if first.immediate8() == 0 => (Register::None, true),
            _ => return None,
        };

        // Find the branch that depends on the null check.
        let mut name_loaded = false;
        let mut branch = None;
        for inst in decoder.iter().take(12) {
            name_loaded |= inst.ip() == name_ref;
            match inst.flow_control() {
                FlowControl::Next => {
                    if inst.code() == Code::Test_rm64_r64
                        && inst.op0_register() == register
                        && inst.op1_register() == register
                    {
                        compared = true;
                    } else if inst.rflags_modified() & RflagsBits::ZF != 0 {
                        compared = false;
                    }
                }
                FlowControl::ConditionalBranch if compared => {
                    branch = match inst.code() {
                        Code::Jne_rel8_64 | Code::Jne_rel32_64 => {
                            Some((inst.next_ip(), inst.near_branch_target()))
                        }
                        Code::Je_rel8_64 | Code::Je_rel32_64 => {
                            Some((inst.near_branch_target(), inst.next_ip()))
                        }
                        _ => None,
                    };
                    break;
                }
                _ => return None,
            }
        }
        let (null, not_null) = branch?;

        // If it is null there has to be a call, and then the singleton is read again.
        let mut setup = None;
        let mut reloaded = false;
        let mut decoder = decode(null)?;
        for _ in 0..8 {
            let inst = decoder.decode();
            match inst.flow_control() {
                FlowControl::Next => {
                    if setup.is_some()
                        && inst.memory_base() == Register::RIP
                        && inst.ip_rel_memory_address() == singleton
                    {
                        reloaded = true;
                        break;
                    }
                }
                FlowControl::UnconditionalBranch => decoder = decode(inst.near_branch_target())?,
                FlowControl::Call if setup.is_none() => setup = Some(inst.near_branch_target()),
                _ => break,
            }
        }
        if !reloaded {
            return None;
        }

        // If it is not null then the next call has to get the name.
        let mut decoder = decode(not_null)?;
        for _ in 0..24 {
            let inst = decoder.decode();
            name_loaded |= inst.ip() == name_ref;
            match inst.flow_control() {
                FlowControl::Next => {}
                FlowControl::UnconditionalBranch => decoder = decode(inst.near_branch_target())?,
                FlowControl::Call | FlowControl::IndirectCall if name_loaded => {
                    return Some((singleton, setup?));
                }
                _ => return None,
            }
        }
        None
    };

    (name_ref.saturating_sub(0x100)..name_ref)
        .filter_map(match_get)
        .collect()
}

/// Checks that `function` reads `singleton` and stores a pointer in it.
fn is_setup_singleton(img: &Image<'_>, function: u64, singleton: u64) -> Result<bool> {
    use iced_x86::{Code, Register};

    let mut read = false;
    let mut written = false;
    let mut count = 0;
    disassemble(img, function, |inst| {
        if inst.memory_base() == Register::RIP && inst.ip_rel_memory_address() == singleton {
            match inst.code() {
                Code::Mov_rm64_r64 => written = true,
                Code::Mov_r64_rm64 | Code::Cmp_rm64_imm8 | Code::Cmp_rm64_r64 => read = true,
                _ => {}
            }
        }
        count += 1;
        Ok(if count < 1000 && !(read && written) {
            Control::Continue
        } else {
            Control::Exit
        })
    })?;
    Ok(read && written)
}

/// static void IConsoleManager::SetupSingleton()
#[derive(Debug, PartialEq)]
#[cfg_attr(
    feature = "serde-resolvers",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct ConsoleManagerSingleton(pub u64);
impl_resolver_singleton!(all, ConsoleManagerSingleton, |ctx| async {
    // Console variables that the engine registers or looks up with `IConsoleManager::Get()`.
    // The code that uses them calls SetupSingleton if there is no console manager yet.
    let names = [
        "r.DumpingMovie",
        "r.FullScreenMode",
        "r.VSync",
        "r.MobileHDR",
    ];
    let names = names.map(|name| format!("{name}\0"));
    let strings = util::tchar_strings(ctx, names.iter().map(String::as_str)).await;

    let img = ctx.image();
    let refs = if util::is_elf(img) {
        util::scan_xrefs(ctx, &strings).await
    } else {
        join_all(
            strings
                .into_iter()
                .map(|addr| ctx.scan(Pattern::new(format!("48 8d 15 X0x{addr:x}")).unwrap())),
        )
        .await
        .concat()
    };

    let fns = refs
        .into_iter()
        .flat_map(|name_ref| find_console_manager_get(img, name_ref))
        .unique()
        .filter(|(singleton, setup)| is_setup_singleton(img, *setup, *singleton).unwrap_or(false))
        .map(|(_, setup)| setup);

    Ok(ConsoleManagerSingleton(ensure_one(fns)?))
});

/// void UObjectBaseUtility::GetPathName(class UObjectBaseUtility const* this, class UObject const* StopOuter, class FString* ResultString)
#[derive(Debug, PartialEq)]
#[cfg_attr(
    feature = "serde-resolvers",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct UObjectBaseUtilityGetPathName(pub u64);
impl_resolver_singleton!(all, UObjectBaseUtilityGetPathName, |ctx| async {
    let patterns = [
        "40 53 48 81 EC 50 02 00 00 48 8B 05 ?? ?? ?? ?? 48 33 C4 48 89 84 24 ?? ?? ?? ?? 48 8D 44 24",
    ];
    let res = join_all(patterns.iter().map(|p| ctx.scan(Pattern::new(p).unwrap()))).await;
    Ok(Self(ensure_one(res.into_iter().flatten())?))
});
