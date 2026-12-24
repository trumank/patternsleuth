use std::{collections::HashMap, fmt::Debug, ops::Range};

use futures::{future::join_all, join, try_join};
use iced_x86::{
    Code, Decoder, DecoderOptions, FlowControl, Instruction, InstructionInfoFactory, Mnemonic,
    OpAccess, OpKind, Register,
};
use itertools::Itertools;
use object::SectionKind;

use patternsleuth_scanner::Pattern;

use crate::{
    Addressable, Image, MemoryTrait,
    disassemble::Control,
    resolvers::{
        Result, bail_out, ensure_one, impl_resolver_singleton, try_ensure_one, unreal::util,
    },
};

#[derive(Debug, PartialEq)]
#[cfg_attr(
    feature = "serde-resolvers",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct GUObjectArray(pub u64);
impl_resolver_singleton!(all, GUObjectArray, |ctx| async {
    let (patterns, methods, init) = join!(
        ctx.resolve(GUObjectArrayPatterns::resolver()),
        ctx.resolve(GUObjectArrayMethods::resolver()),
        ctx.resolve(GUObjectArrayInit::resolver()),
    );
    // every method that found something has to agree
    let found = [
        patterns.as_ref().ok().map(|r| r.0),
        methods.as_ref().ok().map(|r| r.0),
        init.as_ref().ok().map(|r| r.0),
    ];
    if found.iter().all(Option::is_none) {
        patterns?;
        methods?;
        init?;
    }
    Ok(Self(ensure_one(found.into_iter().flatten())?))
});

#[derive(Debug, PartialEq)]
#[cfg_attr(
    feature = "serde-resolvers",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct GUObjectArrayPatterns(pub u64);
impl_resolver_singleton!(all, GUObjectArrayPatterns, |ctx| async {
    let patterns = [
        "8B 05 ?? ?? ?? ?? 3B 05 ?? ?? ?? ?? 75 ?? 48 8D 15 ?? ?? ?? ?? 48 8D 0D | ?? ?? ?? ?? E8 ?? ?? ?? ?? 48 8D 05",
        "74 ?? 48 8D 0D | ?? ?? ?? ?? C6 05 ?? ?? ?? ?? 01 E8 ?? ?? ?? ?? C6 05 ?? ?? ?? ?? 01",
        "75 ?? 48 ?? ?? 48 8D 0D | ?? ?? ?? ?? E8 ?? ?? ?? ?? 45 33 C9 4C 89 74 24",
        "45 84 c0 48 c7 41 10 00 00 00 00 b8 ff ff ff ff 4c 8d 1d | ?? ?? ?? ?? 89 41 08 4c 8b d1 4c 89 19 0f 45 05 ?? ?? ?? ?? ff c0 89 41 08 3b 05",
        "81 ce 00 00 00 02 83 e0 fb 89 47 08 48 8d 0d | ?? ?? ?? ?? 48 89 fa 45 31 c0 e8 ?? ?? ?? ??",
    ];
    // mov imm32 pattern for linux
    let patterns1 = [
        /*
        06f97b32 41  39  ee       CMP        R14D ,EBP
        06f97b35 0f  8e  7e       JLE        LAB_06f97cb9
                 01  00  00
        06f97b3b bf  d8  c5       MOV        param_1 ,GUObjectArray
                 ac  0b
        06f97b40 48  8b  74       MOV        param_2 ,qword ptr [RSP  + local_68 ]
                 24  10
        06f97b45 e8  16  d2       CALL       FUN_06f64d60                                     undefined FUN_06f64d60()
                 fc  ff
        06f97b4a e9  6a  01       JMP        LAB_06f97cb9
                 00  00
         */
        "41 39 ee 0f 8e ?? ?? ?? ?? bf | ?? ?? ?? ?? 48 8b 74 24 10 e8 ?? ?? ?? ?? e9",
        /*
        06fa15c8 8b  6f  3c       MOV        EBP ,dword ptr [RDI  + 0x3c ]
        06fa15cb 4c  89  f7       MOV        RDI ,R14
        06fa15ce 31  f6           XOR        ESI ,ESI
        06fa15d0 e8  1b  09       CALL       FUN_06fa1ef0                                     undefined FUN_06fa1ef0()
                 00  00
        06fa15d5 41  39  ef       CMP        R15D ,EBP
        06fa15d8 7e  0d           JLE        LAB_06fa15e7
        06fa15da bf  d8  c5       MOV        EDI ,GUObjectArray
                 ac  0b
        06fa15df 48  89  de       MOV        RSI ,RBX
        06fa15e2 e8  79  37       CALL       FUN_06f64d60                                     undefined FUN_06f64d60()
                 fc  ff
         */
        "8b 6f ?? 4c 89 f7 31 f6 e8 ?? ?? ?? ?? 41 39 ef 7e 0d bf | ?? ?? ?? ?? 48 89 de e8",
    ];
    // `ObjObjects.Num() - ObjFirstGCIndex - <available count>` inlined into a stat update.
    // order and spacing depends on version so capture all three and match against known spacings
    let num_minus_available = [
        "8B 05 [ ?? ?? ?? ?? ] 2B 05 [ ?? ?? ?? ?? ] 2B 05 [ ?? ?? ?? ?? ]",
        // linux adds up the last two first
        "E8 ?? ?? ?? ?? 8B 05 [ ?? ?? ?? ?? ] 8B 0D [ ?? ?? ?? ?? ] 03 0D [ ?? ?? ?? ?? ] 29 C8 87 05",
    ];

    let (res0, res1, res2) = join!(
        join_all(patterns.iter().map(|p| ctx.scan(Pattern::new(p).unwrap()))),
        join_all(patterns1.iter().map(|p| ctx.scan(Pattern::new(p).unwrap()))),
        join_all(
            num_minus_available
                .iter()
                .map(|p| ctx.scan_tagged((), Pattern::new(p).unwrap()))
        ),
    );

    let res1 = res1
        .iter()
        .flatten()
        .map(|a| -> Result<_> { Ok(ctx.image().memory.u32_le(*a)? as u64) });

    let res2 = res2
        .iter()
        .flat_map(|(_, pattern, addresses)| addresses.iter().map(move |a| (pattern, a)))
        .map(|(pattern, a)| -> Result<_> {
            let Some(caps) = ctx.image().memory.captures(pattern, *a)? else {
                return Ok(None);
            };
            let mut operands = [caps[0].rip(), caps[1].rip(), caps[2].rip()];
            operands.sort_unstable();
            Ok(base_from_operands(operands))
        })
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .flatten()
        .map(Ok);

    /// Given the three ascending operand addresses, return the `FUObjectArray` base they belong to
    fn base_from_operands(operands: [u64; 3]) -> Option<u64> {
        [[0x00, 0x24, 0x60], [0x00, 0x24, 0x68], [0x08, 0x20, 0x68]]
            .iter()
            .find_map(|layout| {
                let base = operands[0].checked_sub(layout[0])?;
                layout
                    .iter()
                    .zip(operands)
                    .all(|(offset, operand)| base + offset == operand)
                    .then_some(base)
            })
    }

    Ok(Self(try_ensure_one(
        res0.iter()
            .flatten()
            .map(|a| -> Result<_> { Ok(ctx.image().memory.rip4(*a)?) })
            .chain(res1)
            .chain(res2),
    )?))
});

/// Finds methods of FUObjectArray by string and reads the `this` argument at their call sites.
#[derive(Debug, PartialEq)]
#[cfg_attr(
    feature = "serde-resolvers",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct GUObjectArrayMethods(pub u64);
impl_resolver_singleton!(collect, GUObjectArrayMethods);
impl_resolver_singleton!(PEImage, GUObjectArrayMethods, |ctx| async {
    let strings = join_all(
        [
            "Unable to add more objects to disregard for GC pool (Max: %d)\0",
            "Unexpected concurency while adding new object\0",
        ]
        .map(|s| util::string_pattern(ctx, s)),
    )
    .await
    .concat();
    let refs = util::scan_xrefs(ctx, &strings).await;
    let mut fns = vec![];
    for f in util::root_functions(ctx, &refs)?.into_iter().unique() {
        // the method can be inlined into its caller or have `this` folded into it
        if is_array_method(ctx.image(), f, Register::RCX)? {
            fns.push(f);
        }
    }
    let calls = util::scan_xcalls(ctx, &fns).await;

    Ok(Self(try_ensure_one(
        calls
            .into_iter()
            .map(|call| this_argument(ctx.image(), call))
            .flatten_ok(),
    )?))
});
impl_resolver_singleton!(ElfImage, GUObjectArrayMethods, |ctx| async {
    // 4.8 to 4.10 only have the second string
    let messages = [
        "Unable to add more objects to disregard for GC pool (Max: %d)\0",
        "Unexpected concurency while adding new object\0",
    ];
    let mut strings = util::tchar_strings(ctx, messages).await;
    strings.extend(
        join_all(messages.map(|s| ctx.scan(util::utf8_pattern(s))))
            .await
            .concat(),
    );
    let refs = util::scan_xrefs(ctx, &strings).await;
    let mut fns = util::root_functions(ctx, &refs)?;
    // the error can be up to two calls away from the method
    for _ in 0..2 {
        let calls = util::scan_xcalls(ctx, &fns).await;
        fns.extend(util::root_functions(ctx, &calls)?);
        fns = fns.into_iter().unique().collect();
    }
    let mut methods = vec![];
    for f in fns {
        if is_array_method(ctx.image(), f, Register::RDI)? {
            methods.push(f);
        }
    }
    let calls = util::scan_xcalls(ctx, &methods).await;

    Ok(Self(try_ensure_one(
        calls
            .into_iter()
            .map(|call| elf_this_argument(ctx.image(), call))
            .flatten_ok(),
    )?))
});

/// Follows the value of MaxObjectsNotConsideredByGC from the config read in UObjectBaseInit to the array.
#[derive(Debug, PartialEq)]
#[cfg_attr(
    feature = "serde-resolvers",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct GUObjectArrayInit(pub u64);
impl_resolver_singleton!(collect, GUObjectArrayInit);
impl_resolver_singleton!(PEImage, GUObjectArrayInit, |ctx| async {
    let (keys, max_keys) = join!(
        ctx.scan(util::utf16_pattern("MaxObjectsNotConsideredByGC\0")),
        ctx.scan(util::utf16_pattern("gc.MaxObjectsInGame\0")),
    );
    // the key starts with `gc.` in later versions
    let prefix = util::utf16("gc.");
    let keys = keys
        .into_iter()
        .map(|key| {
            let start = key - prefix.len() as u64;
            match ctx.image().memory.range(start..key) {
                Ok(data) if data == prefix => start,
                _ => key,
            }
        })
        .collect_vec();
    let refs = util::scan_xrefs(ctx, &keys).await;

    // the second key and the `MaxObjectsNotConsideredByGC` member were added in 4.11
    let has_max_member = !max_keys.is_empty();
    let mut arrays = vec![];
    for reference in refs {
        let globals = max_objects_globals(ctx.image(), reference, &keys, has_max_member)?;
        if has_max_member {
            arrays.extend(globals.stores.iter().filter_map(|max| globals.array(*max)));
        } else {
            // up to 4.10 the value is stored in `ObjFirstGCIndex` and in `ArrayMax` of `ObjObjects`
            match globals.stores.iter().sorted().dedup().collect_vec()[..] {
                [array] => arrays.push(*array),
                [array, max] if array + 0x1c == *max => arrays.push(*array),
                _ => {}
            }
        }
    }
    let array = ensure_one(arrays)?;
    if !is_data(ctx.image(), array)? {
        bail_out!("expected the address of a global");
    }
    Ok(Self(array))
});
impl_resolver_singleton!(ElfImage, GUObjectArrayInit, |ctx| async {
    // the key starts with `gc.` from 4.11 on, which other methods cover
    let keys = util::tchar_strings(ctx, ["MaxObjectsNotConsideredByGC\0"]).await;
    let refs = util::scan_xrefs(ctx, &keys).await;
    Ok(Self(try_ensure_one(
        refs.into_iter()
            .map(|reference| elf_permanent_pool_array(ctx.image(), reference))
            .flatten_ok(),
    )?))
});

/// Address of the array that UObjectBaseInit passes the value to that it reads with the key at `reference`.
#[cfg(feature = "image-elf")]
fn elf_permanent_pool_array(img: &Image<'_>, reference: u64) -> Result<Option<u64>> {
    let Some(f) = img.get_root_function(reference)? else {
        return Ok(None);
    };
    //   lea rcx, [slot]
    //   mov edx, Key
    //   call FConfigCacheIni::GetInt
    //   ...
    //   mov esi, [slot]
    //   mov edi, GUObjectArray
    //   call FUObjectArray::AllocatePermanentObjectPool
    let data = img.memory.range(f.range.clone())?;
    let mut slot = None;
    let mut has_value = false;
    let mut this = None;
    for inst in Decoder::with_ip(64, data, f.range.start, DecoderOptions::NONE).iter() {
        let memory = (inst.memory_base(), inst.memory_displacement64());
        let is_after = inst.ip() > reference;
        match (inst.code(), inst.op0_register()) {
            (Code::Lea_r64_m, Register::RCX) if !is_after => slot = Some(memory),
            (Code::Mov_r32_rm32, Register::ESI) => {
                has_value = is_after && inst.memory_base() != Register::None && slot == Some(memory)
            }
            (_, Register::ESI | Register::RSI) => has_value = false,
            (Code::Mov_r32_imm32, Register::EDI) => this = Some(inst.immediate32() as u64),
            (_, Register::EDI | Register::RDI) => this = None,
            _ if inst.flow_control() == FlowControl::Call => {
                if has_value && let Some(address) = this {
                    return Ok(is_data(img, address)?.then_some(address));
                }
                has_value = false;
                this = None;
            }
            _ => {}
        }
    }
    Ok(None)
}

/// Value of a register or stack slot
#[derive(Debug, Clone, Copy, PartialEq)]
enum Value {
    /// Address of a global
    Address(u64),
    /// Offset from the return value of the function at the first address
    Return(u64, u64),
    /// Address of a stack slot relative to `rsp` at the start of the function
    Stack(u64),
    /// Value of MaxObjectsNotConsideredByGC
    MaxObjects,
}

/// Known values as far as straight line decoding can tell
#[derive(Debug, Default)]
struct Values {
    registers: HashMap<Register, Value>,
    stack: HashMap<u64, Value>,
    /// Bytes `rsp` was lowered by so far
    frame: i64,
    /// Bytes `rsp` is lowered by in the body of the function
    body_frame: i64,
}
impl Values {
    fn register(&self, register: Register) -> Option<Value> {
        match register.full_register() {
            Register::RSP => Some(Value::Stack(self.frame.wrapping_neg() as u64)),
            register => self.registers.get(&register).copied(),
        }
    }
    /// Address of the memory operand
    fn memory_address(&self, inst: &Instruction) -> Option<Value> {
        if inst.is_ip_rel_memory_operand() {
            return Some(Value::Address(inst.ip_rel_memory_address()));
        }
        if inst.memory_index() != Register::None || inst.segment_prefix() != Register::None {
            return None;
        }
        let offset = inst.memory_displacement64();
        match self.register(inst.memory_base()) {
            Some(Value::Address(address)) => Some(Value::Address(address.wrapping_add(offset))),
            Some(Value::Return(f, base)) => Some(Value::Return(f, base.wrapping_add(offset))),
            Some(Value::Stack(base)) => Some(Value::Stack(base.wrapping_add(offset))),
            _ => None,
        }
    }
    /// Value written to the first operand
    fn result(&self, inst: &Instruction) -> Option<Value> {
        match inst.mnemonic() {
            Mnemonic::Lea => self.memory_address(inst),
            Mnemonic::Mov | Mnemonic::Movsxd => match inst.op1_kind() {
                OpKind::Register => self.register(inst.op1_register()),
                OpKind::Memory => match self.memory_address(inst)? {
                    // only the low half of the slot is the config value
                    Value::Stack(..) if inst.code() == Code::Mov_r64_rm64 => None,
                    Value::Stack(slot) => self.stack.get(&slot).copied(),
                    _ => None,
                },
                _ => None,
            },
            _ => None,
        }
    }
    fn step(&mut self, inst: &Instruction, info: &mut InstructionInfoFactory) {
        if matches!(
            inst.flow_control(),
            FlowControl::Call | FlowControl::IndirectCall
        ) {
            for register in VOLATILE_REGISTERS {
                self.registers.remove(&register);
            }
            if inst.is_call_near() {
                self.registers
                    .insert(Register::RAX, Value::Return(inst.near_branch_target(), 0));
            }
            return;
        }
        let size = inst.try_immediate(1).unwrap_or_default() as i64;
        match inst.mnemonic() {
            Mnemonic::Push => self.frame += 8,
            Mnemonic::Pop => self.frame -= 8,
            Mnemonic::Sub if inst.op0_register() == Register::RSP => self.frame += size,
            Mnemonic::Add if inst.op0_register() == Register::RSP => self.frame -= size,
            // the code after an early return uses the full frame again
            Mnemonic::Ret | Mnemonic::Jmp => self.frame = self.body_frame,
            _ => {}
        }
        self.body_frame = self.body_frame.max(self.frame);
        let result = self.result(inst);
        for used in info.info(inst).used_registers() {
            if is_write(used.access()) {
                self.registers.remove(&used.register().full_register());
            }
        }
        match inst.op0_kind() {
            OpKind::Register => {
                if let Some(value) = result {
                    self.registers
                        .insert(inst.op0_register().full_register(), value);
                }
            }
            OpKind::Memory if inst.mnemonic() == Mnemonic::Mov => {
                if let Some(Value::Stack(slot)) = self.memory_address(inst) {
                    match result {
                        Some(value) => self.stack.insert(slot, value),
                        None => self.stack.remove(&slot),
                    };
                }
            }
            _ => {}
        }
    }
}

const ARGUMENT_REGISTERS: [Register; 4] =
    [Register::RCX, Register::RDX, Register::R8, Register::R9];

const VOLATILE_REGISTERS: [Register; 7] = [
    Register::RAX,
    Register::RCX,
    Register::RDX,
    Register::R8,
    Register::R9,
    Register::R10,
    Register::R11,
];

fn is_write(access: OpAccess) -> bool {
    matches!(
        access,
        OpAccess::Write | OpAccess::CondWrite | OpAccess::ReadWrite | OpAccess::ReadCondWrite
    )
}

/// Decodes `range` in order and calls `visitor` with the known values before each instruction.
fn track_values(
    img: &Image<'_>,
    range: Range<u64>,
    mut values: Values,
    mut visitor: impl FnMut(&Instruction, &mut Values) -> Result<Control>,
) -> Result<()> {
    let data = img.memory.range(range.clone())?;
    let mut info = InstructionInfoFactory::new();
    for inst in Decoder::with_ip(64, data, range.start, DecoderOptions::NONE).iter() {
        if inst.is_invalid() || !matches!(visitor(&inst, &mut values)?, Control::Continue) {
            break;
        }
        values.step(&inst, &mut info);
    }
    Ok(())
}

/// Address of the global a value points to.
fn global_address(img: &Image<'_>, value: Option<Value>) -> Result<Option<u64>> {
    Ok(match value {
        Some(Value::Address(address)) => Some(address),
        Some(Value::Return(f, offset)) => {
            returned_address(img, f)?.map(|address| address.wrapping_add(offset))
        }
        _ => None,
    })
}

/// Address of the static returned by an accessor such as `GetUObjectArray` in 4.8 to 4.10.
fn returned_address(img: &Image<'_>, f: u64) -> Result<Option<u64>> {
    let Some(f) = img.get_function(f)? else {
        return Ok(None);
    };
    let mut returned = vec![];
    track_values(img, f.range, Values::default(), |inst, values| {
        if inst.flow_control() == FlowControl::Return {
            returned.push(values.register(Register::RAX));
        }
        Ok(Control::Continue)
    })?;
    Ok(match returned.first() {
        Some(Some(value @ Value::Address(address)))
            if returned.iter().all(|r| r.as_ref() == Some(value)) =>
        {
            Some(*address)
        }
        _ => None,
    })
}

/// Whether a global object can be at `address`.
/// The end of `.data` is missing in files, so an address without a section is accepted.
fn is_data(img: &Image<'_>, address: u64) -> Result<bool> {
    let is_constant = img
        .memory
        .get_section_containing(address)
        .is_ok_and(|section| section.kind() == SectionKind::ReadOnlyData);
    Ok(!is_constant && img.get_function(address)?.is_none())
}

/// Whether the function at `f` uses `ObjLastNonGCIndex` through its `this` argument.
fn is_array_method(img: &Image<'_>, f: u64, this: Register) -> Result<bool> {
    let Some(range) = contiguous_function(img, f)? else {
        return Ok(false);
    };
    let mut values = Values::default();
    values.registers.insert(this, Value::Address(0));
    let mut found = false;
    track_values(img, range, values, |inst, values| {
        // the second offset is used from 5.8 on
        found = inst.memory_size().size() == 4
            && matches!(
                values.memory_address(inst),
                Some(Value::Address(0x4 | 0x24))
            );
        Ok(if found {
            Control::Break
        } else {
            Control::Continue
        })
    })?;
    Ok(found)
}

/// Address of the global passed as the first argument by the call at `call`.
fn this_argument(img: &Image<'_>, call: u64) -> Result<Option<u64>> {
    let Some(f) = img.get_function(call)? else {
        return Ok(None);
    };
    let mut this = None;
    track_values(img, f.range, Values::default(), |inst, values| {
        if inst.ip() == call {
            this = values.register(Register::RCX);
            return Ok(Control::Break);
        }
        Ok(Control::Continue)
    })?;
    Ok(match global_address(img, this)? {
        Some(address) if is_data(img, address)? => Some(address),
        _ => None,
    })
}

/// Address of the global that is loaded into RDI for the call at `call`.
fn elf_this_argument(img: &Image<'_>, call: u64) -> Result<Option<u64>> {
    let Some(f) = img.get_root_function(call)? else {
        return Ok(None);
    };
    let data = img.memory.range(f.range.start..call)?;
    let mut this = None;
    for inst in Decoder::with_ip(64, data, f.range.start, DecoderOptions::NONE).iter() {
        match inst.code() {
            // executables that are not position independent use the address directly
            Code::Mov_r32_imm32 if inst.op0_register() == Register::EDI => {
                this = Some(inst.immediate32() as u64);
            }
            Code::Lea_r64_m if inst.op0_register() == Register::RDI => {
                this = inst
                    .is_ip_rel_memory_operand()
                    .then(|| inst.ip_rel_memory_address());
            }
            _ if inst.flow_control() == FlowControl::Call
                || (inst.op0_kind() == OpKind::Register
                    && inst.op0_register().full_register() == Register::RDI) =>
            {
                this = None;
            }
            _ => {}
        }
    }
    Ok(match this {
        Some(address) if is_data(img, address)? => Some(address),
        _ => None,
    })
}

/// Range of the function containing `address` including the chained parts that directly follow it.
fn contiguous_function(img: &Image<'_>, address: u64) -> Result<Option<Range<u64>>> {
    let Some(root) = img.get_root_function(address)? else {
        return Ok(None);
    };
    let mut range = root.range.clone();
    while let Some(next) = img.get_function(range.end)?
        && next.range.start == range.end
        && img.get_root_function(range.end)?.map(|f| f.range.start) == Some(root.range.start)
    {
        range.end = next.range.end;
    }
    Ok(Some(range))
}

/// Globals used by UObjectBaseInit and by the functions it passes MaxObjectsNotConsideredByGC to
#[derive(Debug, Default)]
struct MaxObjectsGlobals {
    /// Addresses the value is written to
    stores: Vec<u64>,
    /// All addresses that are written to or taken
    used: Vec<u64>,
}
impl MaxObjectsGlobals {
    /// Start of the array whose `MaxObjectsNotConsideredByGC` member is at `max`.
    fn array(&self, max: u64) -> Option<u64> {
        let is_used = |offset| self.used.contains(&max.wrapping_add_signed(offset));
        // `ObjFirstGCIndex` is set next to it
        if !is_used(-0x8) {
            return None;
        }
        // `ObjObjects` is allocated by the same function
        // it follows the indices up to 5.7 and is the first member from 5.8 on
        match (is_used(0x8), is_used(-0x28)) {
            (true, false) => Some(max - 0x8),
            (false, true) => Some(max - 0x28),
            _ => None,
        }
    }

    /// Records the global used by `inst` and enters calls that receive the value.
    fn visit(
        &mut self,
        img: &Image<'_>,
        inst: &Instruction,
        values: &Values,
        depth: usize,
    ) -> Result<()> {
        if inst.is_call_near() || inst.is_jmp_short_or_near() {
            let is_max = |r: Register| values.register(r) == Some(Value::MaxObjects);
            let depth = match depth {
                0 => return Ok(()),
                _ if ARGUMENT_REGISTERS.into_iter().any(is_max) => depth - 1,
                // the callee may be the allocation of `ObjObjects`
                _ if !self.stores.is_empty() => 0,
                _ => return Ok(()),
            };
            // jumps inside of a function do not lead to the start of one
            let range = match contiguous_function(img, inst.near_branch_target()) {
                Ok(Some(range)) if range.start == inst.near_branch_target() => range,
                _ => return Ok(()),
            };
            let passed = Values {
                registers: values
                    .registers
                    .iter()
                    .filter(|(_, value)| !matches!(value, Value::Stack(..)))
                    .map(|(register, value)| (*register, *value))
                    .collect(),
                ..Default::default()
            };
            return track_values(img, range, passed, |inst, values| {
                self.visit(img, inst, values, depth)?;
                Ok(Control::Continue)
            });
        }
        let is_store = inst.op0_kind() == OpKind::Memory && inst.mnemonic() == Mnemonic::Mov;
        if is_store || inst.mnemonic() == Mnemonic::Lea {
            if let Some(address) = global_address(img, values.memory_address(inst))? {
                self.used.push(address);
                if inst.code() == Code::Mov_rm32_r32
                    && values.register(inst.op1_register()) == Some(Value::MaxObjects)
                {
                    self.stores.push(address);
                }
            }
        }
        Ok(())
    }
}

/// Follows the value read with one of `keys` at `reference`.
fn max_objects_globals(
    img: &Image<'_>,
    reference: u64,
    keys: &[u64],
    has_max_member: bool,
) -> Result<MaxObjectsGlobals> {
    let mut globals = MaxObjectsGlobals::default();
    let Some(range) = contiguous_function(img, reference)? else {
        return Ok(globals);
    };
    let mut key_used = false;
    let mut converted = false;
    track_values(img, range, Values::default(), |inst, values| {
        if converted {
            values.registers.insert(Register::RAX, Value::MaxObjects);
            converted = false;
        }
        if inst.is_ip_rel_memory_operand() && keys.contains(&inst.ip_rel_memory_address()) {
            key_used = true;
        } else if inst.is_call_near()
            && let Some(Value::Address(key)) = values.register(Register::R8)
            && keys.contains(&key)
            && let Some(Value::Stack(slot)) = values.register(Register::R9)
        {
            // GConfig->GetInt(Section, Key, Value, Filename)
            values.stack.insert(slot, Value::MaxObjects);
        } else if inst.is_call_near_indirect() && inst.is_ip_rel_memory_operand() {
            // GetInt can be inlined in later versions
            // the next import called after it looks up the key converts the string to a number
            converted = key_used && has_max_member;
            key_used = false;
        } else {
            globals.visit(img, inst, values, 2)?;
        }
        Ok(Control::Continue)
    })?;
    Ok(globals)
}

/// public: void __cdecl FUObjectArray::AllocateUObjectIndex(class UObjectBase *, bool)
#[derive(Debug, PartialEq)]
#[cfg_attr(
    feature = "serde-resolvers",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct FUObjectArrayAllocateUObjectIndex(pub u64);
impl_resolver_singleton!(all, FUObjectArrayAllocateUObjectIndex, |ctx| async {
    let strings = util::string_pattern(
        ctx,
        "Unable to add more objects to disregard for GC pool (Max: %d)\0",
    )
    .await;
    let refs = util::scan_xrefs(ctx, &strings).await;
    let fns = util::root_functions(ctx, &refs)?;
    Ok(Self(ensure_one(fns)?))
});

/// public: void __cdecl FUObjectArray::FreeUObjectIndex(class UObjectBase *)
#[derive(Debug, PartialEq)]
#[cfg_attr(
    feature = "serde-resolvers",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct FUObjectArrayFreeUObjectIndex(pub u64);
impl_resolver_singleton!(all, FUObjectArrayFreeUObjectIndex, |ctx| async {
    let refs_future = async {
        let search_strings = [
            "Removing object (0x%016llx) at index %d but the index points to a different object (0x%016llx)!",
            "Unexpected concurency while adding new object",
        ];
        let strings = join_all(
            search_strings
                .into_iter()
                .map(|s| util::string_pattern(ctx, s)),
        )
        .await
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
        Ok(util::scan_xrefs(ctx, &strings).await)
    };

    // same string is present in both functions so resolve the other so we can filter it out
    let (allocate_uobject, refs) = try_join!(
        ctx.resolve(FUObjectArrayAllocateUObjectIndex::resolver()),
        refs_future,
    )?;

    let fns = refs
        .into_iter()
        .map(|r| -> Result<_> { Ok(ctx.image().get_root_function(r)?.map(|f| f.range.start)) })
        .collect::<Result<Vec<_>>>()? // TODO avoid this collect?
        .into_iter()
        .flatten()
        .filter(|f| *f != allocate_uobject.0);

    Ok(FUObjectArrayFreeUObjectIndex(ensure_one(fns)?))
});

/// void __cdecl UObjectBaseShutdown(void)
/// could be used to determine object listener offsets, but only for recent UE versions
#[derive(Debug, PartialEq)]
#[cfg_attr(
    feature = "serde-resolvers",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct UObjectBaseShutdown(pub u64);
impl_resolver_singleton!(collect, UObjectBaseShutdown);

impl_resolver_singleton!(PEImage, UObjectBaseShutdown, |ctx| async {
    let strings = util::string_pattern(
        ctx,
        "All UObject delete listeners should be unregistered when shutting down the UObject array\0",
    )
    .await;
    let refs = util::scan_xrefs(ctx, &strings).await;
    let fns = util::root_functions(ctx, &refs)?;
    Ok(UObjectBaseShutdown(ensure_one(fns)?))
});

impl_resolver_singleton!(ElfImage, UObjectBaseShutdown, |ctx| async {
    let strings = util::string_pattern(
        ctx,
        "All UObject delete listeners should be unregistered when shutting down the UObject array\0",
    )
    .await;
    let refs = util::scan_xrefs(ctx, &strings).await;
    let fns = util::root_functions(ctx, &refs)?;
    let fns = {
        // on linux both functions are not inlined, we need to find the caller
        let callsites = util::scan_xcalls(ctx, &fns).await;
        util::root_functions(ctx, &callsites)?
    };
    Ok(UObjectBaseShutdown(ensure_one(fns)?))
});
