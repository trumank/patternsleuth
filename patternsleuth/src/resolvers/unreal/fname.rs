use std::collections::HashSet;
use std::fmt::Debug;

use futures::future::join_all;
use iced_x86::{
    Code, Decoder, DecoderOptions, FlowControl, Instruction, Mnemonic, OpKind, Register,
};

use patternsleuth_scanner::Pattern;

use crate::resolvers::ResolveError;
use crate::{
    Addressable, Image, MemoryTrait,
    resolvers::{
        AsyncContext, Result, ensure_one, impl_resolver_singleton, try_ensure_one, unreal::util,
    },
};

/// public: __cdecl FName::FName(wchar_t const *, enum EFindName)
#[derive(Debug, PartialEq)]
#[cfg_attr(
    feature = "serde-resolvers",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct FNameCtorWchar(pub u64);
impl_resolver_singleton!(collect, FNameCtorWchar);

// for linux we find a function caontains following strings
/*
FEngineLoop::LoadPreInitModules:
 FModuleManager::LoadModule called with following FName
    Engine
    Renderer
    AnimGraphRuntime
    Landscape
    RenderCore
*/
impl_resolver_singleton!(ElfImage, FNameCtorWchar, |ctx| async {
    use crate::resolvers::ResolveError;
    use std::collections::HashSet;

    // From 4.23 on the constructor measures the string and checks if it has wide characters.
    // The find type stays in edx for the function that it calls after that.
    let body = format!(
        "53 48 89 f0 48 89 fb 48 85 f6 74 ?? 0f b7 38 31 c9 48 89 c6 66 85 ff 74 ?? {} 48 29 c6 48 d1 ee 89 f6 48 09 ce 48 89 c7 e8 ?? ?? ?? ?? 48 89 03 5b c3",
        "?? ".repeat(0x2f)
    );
    if let Ok(constructor) = ensure_one(ctx.scan(Pattern::new(body).unwrap()).await) {
        return Ok(Self(constructor));
    }
    if let Some(constructor) = most_called_with_name(ctx).await {
        return Ok(Self(constructor));
    }

    let strings = [
        "\0Engine\0",
        "\0Renderer\0",
        "\0AnimGraphRuntime\0",
        "\0Landscape\0",
        "\0RenderCore\0",
    ];

    // find the strings
    let strings = join_all(strings.iter().map(|s| ctx.scan(util::utf16_pattern(s)))).await;
    let strings: Vec<Vec<_>> = strings
        .into_iter()
        .map(|pats| pats.into_iter().map(|addr| addr + 2).collect())
        .collect();
    //eprintln!("Find each pattern @ {:?}", strings);
    // find refs to them
    let refs: Vec<_> = join_all(strings.iter().map(|addr| util::scan_xrefs(ctx, addr))).await;
    //eprintln!("Find pattern refs @ {:?}", refs);
    let fns: Vec<_> = refs
        .into_iter()
        .flat_map(|addr| util::root_functions(ctx, &addr).ok())
        .collect();
    //eprintln!("Find pattern fns @ {:?}", fns);
    //strings.into_iter().map(|addr| async move { util::root_functions(ctx, &util::scan_xrefs(ctx, &addr).await ) } ).collect();

    // find fns of these refs
    let fns = fns
        .into_iter()
        .reduce(|x, y| {
            let x: HashSet<u64> = HashSet::from_iter(x);
            let y: HashSet<u64> = HashSet::from_iter(y);
            x.intersection(&y).cloned().collect::<Vec<_>>()
        })
        .unwrap();

    // output fns
    //eprintln!("Found all fns at {:?}", fns);
    let fnLoadPreInitModules = ensure_one(fns)?;
    let pattern = Pattern::new("ba 01 00 00 00 e8 | ?? ?? ?? ??").unwrap();
    // found fLoadPreInitModules, try find target
    /*
        03f30310 53              PUSH       RBX
        03f30311 48  83  ec       SUB        RSP ,0x30
                 30
        03f30315 e8  c6  25       CALL       FUN_06c928e0                                     undefined FUN_06c928e0()
                 d6  02
        03f3031a 48  89  c3       MOV        RBX ,RAX
        03f3031d 48  8d  7c       LEA        RDI => local_10 ,[RSP  + 0x28 ]
                 24  28
        03f30322 be  38  8a       MOV        ESI ,u_Engine_00868a38                           = u"Engine"
                 86  00
        03f30327 ba  01  00       MOV        EDX ,0x1 <--- pat
                 00  00
        03f3032c e8  af  71       CALL       FName::FName     <- call                                void FName(undefined8 * this, us
                 dc  02
    */
    let mem = ctx
        .image()
        .memory
        .get_section_containing(fnLoadPreInitModules)
        .unwrap();
    let index = fnLoadPreInitModules - mem.address();
    let mut result = None;
    for i in 0..48 {
        if pattern.is_match(mem.data(), mem.address() as usize, (index + i) as usize) {
            result = ctx
                .image()
                .memory
                .rip4(fnLoadPreInitModules + i + pattern.custom_offset as u64)
                .ok();
        }
    }
    // how to scan code from X?
    let result = result.ok_or(ResolveError::new_msg("cannot find address"))?;
    /*
    Post check
    if util::root_functions(ctx, &[result]).unwrap()[0] == result {
        eprintln!("ok!!");
    }
    */
    Ok(Self(result))
});

/// Finds the function that is called the most with a wide string and `FNAME_Add`.
/// In older versions that is the constructor by a wide margin.
#[cfg(feature = "image-elf")]
async fn most_called_with_name(ctx: &AsyncContext<'_>) -> Option<u64> {
    use iced_x86::OpKind;
    use std::collections::HashMap;

    let img = ctx.image();
    let is_wide = |address: u64| {
        let bytes = img.memory.range(address..address + 4);
        bytes.is_ok_and(|b| b[0] != 0 && b[1] == 0 && b[3] == 0)
    };
    //   mov esi, Name
    //   mov edx, FNAME_Add
    //   call FName::FName
    let mut calls = HashMap::<u64, usize>::new();
    for address in ctx.scan(Pattern::new("ba 01 00 00 00").unwrap()).await {
        let mut name = match img.memory.range(address - 5..address) {
            Ok([0xbe, name @ ..]) => name.try_into().ok().map(u32::from_le_bytes),
            _ => None,
        }
        .map(u64::from);
        let Ok(bytes) = img.memory.range_from(address..) else {
            continue;
        };
        for inst in Decoder::with_ip(64, bytes, address, DecoderOptions::NONE)
            .iter()
            .take(6)
        {
            match inst.flow_control() {
                FlowControl::Next if inst.op0_register().full_register() == Register::RSI => {
                    name = if inst.is_ip_rel_memory_operand() && inst.mnemonic() == Mnemonic::Lea {
                        Some(inst.ip_rel_memory_address())
                    } else if inst.op1_kind() == OpKind::Immediate32 {
                        Some(inst.immediate32().into())
                    } else {
                        None
                    };
                }
                FlowControl::Next => {}
                FlowControl::Call if name.is_some_and(is_wide) => {
                    *calls.entry(inst.near_branch_target()).or_default() += 1;
                    break;
                }
                _ => break,
            }
        }
    }
    let count = |f: Option<&(u64, usize)>| f.map_or(0, |(_, count)| *count);
    let mut calls = calls.into_iter().collect::<Vec<_>>();
    calls.sort_unstable_by_key(|(_, count)| std::cmp::Reverse(*count));
    let is_clear = count(calls.first()) >= 1000 && count(calls.first()) > count(calls.get(1)) * 2;
    is_clear.then(|| calls[0].0)
}

#[cfg(feature = "image-pe")]
mod wchar_ctor {
    use std::collections::{HashMap, HashSet};

    use iced_x86::{
        Decoder, DecoderOptions, FlowControl, Instruction, InstructionInfoFactory, Mnemonic,
        OpAccess, OpKind, Register,
    };

    use crate::{Image, MemoryTrait};

    /// What a register or stack slot holds while a constructor is followed.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Value {
        /// First argument
        This,
        /// Second argument or a pointer into that string
        Name,
        /// Third argument
        FindType,
        /// Fourth argument
        Fourth,
        Const(u64),
        /// Stack address relative to the entry of the constructor
        Stack(i64),
    }

    #[derive(Clone, Default)]
    struct TraceState {
        values: HashMap<Register, Value>,
        slots: HashMap<i64, Value>,
    }
    impl TraceState {
        fn get(&self, register: Register) -> Option<Value> {
            self.values.get(&register.full_register()).copied()
        }
        fn set(&mut self, register: Register, value: Option<Value>) {
            let register = register.full_register();
            match value {
                Some(value) => self.values.insert(register, value),
                None => self.values.remove(&register),
            };
        }
        /// Stack slot the memory operand refers to
        fn slot(&self, i: &Instruction) -> Option<i64> {
            match self.get(i.memory_base()) {
                Some(Value::Stack(base)) if i.memory_index() == Register::None => {
                    Some(base.wrapping_add(i.memory_displacement64() as i64))
                }
                _ => None,
            }
        }
        fn operand(&self, i: &Instruction, op: u32) -> Option<Value> {
            match i.op_kind(op) {
                OpKind::Register => self.get(i.op_register(op)),
                OpKind::Memory => self.slot(i).and_then(|s| self.slots.get(&s).copied()),
                OpKind::NearBranch16 | OpKind::NearBranch32 | OpKind::NearBranch64 => None,
                _ => i.try_immediate(op).ok().map(Value::Const),
            }
        }
        fn store(&mut self, i: &Instruction, value: Option<Value>) {
            match i.op0_kind() {
                OpKind::Register => self.set(i.op0_register(), value),
                OpKind::Memory => {
                    if let Some(slot) = self.slot(i) {
                        match value {
                            Some(value) => self.slots.insert(slot, value),
                            None => self.slots.remove(&slot),
                        };
                    }
                }
                _ => {}
            }
        }
        fn push(&mut self, value: Option<Value>) {
            if let Some(Value::Stack(rsp)) = self.get(Register::RSP) {
                self.set(Register::RSP, Some(Value::Stack(rsp - 8)));
                match value {
                    Some(value) => self.slots.insert(rsp - 8, value),
                    None => self.slots.remove(&(rsp - 8)),
                };
            }
        }
        fn pop(&mut self) -> Option<Value> {
            let Some(Value::Stack(rsp)) = self.get(Register::RSP) else {
                return None;
            };
            self.set(Register::RSP, Some(Value::Stack(rsp + 8)));
            self.slots.get(&rsp).copied()
        }
    }

    /// Follows a function to find out whether it behaves like `FName::FName(wchar_t const*, EFindName)`.
    ///
    /// All of the following have to hold, which is not the case for any other constructor:
    /// - The second argument points to 16 bit characters.
    /// - The third argument is used as a 32 bit value and there is no fourth one.
    /// - A number after an underscore gets split off.
    /// - The first argument is returned and nothing past the size of an FName is accessed.
    #[derive(Default)]
    pub struct WcharCtorTrace {
        steps: usize,
        wide: bool,
        find_type: bool,
        splits_number: bool,
        returns_this: bool,
        mismatch: bool,
    }
    impl WcharCtorTrace {
        const MAX_STEPS: usize = 0x2000;
        const MAX_DEPTH: usize = 4;

        pub fn check(image: &Image<'_>, function: u64) -> bool {
            // start shallow because the constructor itself or its first callee tends to be enough
            for depth in 0..=Self::MAX_DEPTH {
                let trace = Self::run(image, function, depth);
                if trace.mismatch || !trace.returns_this {
                    return false;
                }
                if trace.is_complete() {
                    return true;
                }
            }
            false
        }

        fn run(image: &Image<'_>, function: u64, max_depth: usize) -> Self {
            let mut state = TraceState::default();
            state.set(Register::RCX, Some(Value::This));
            state.set(Register::RDX, Some(Value::Name));
            state.set(Register::R8, Some(Value::FindType));
            state.set(Register::R9, Some(Value::Fourth));
            state.set(Register::RSP, Some(Value::Stack(0)));

            let mut trace = Self::default();
            trace.follow(image, function, state, max_depth, true);
            trace
        }

        /// Whether everything a callee can show has been seen.
        fn is_complete(&self) -> bool {
            self.wide && self.find_type && self.splits_number
        }

        /// Follows every path through a function and returns the state at the first return.
        fn follow(
            &mut self,
            image: &Image<'_>,
            function: u64,
            state: TraceState,
            depth: usize,
            root: bool,
        ) -> Option<TraceState> {
            let mut info = InstructionInfoFactory::new();
            let mut visited = HashSet::new();
            let mut queue = vec![(function, state)];
            let mut returned = None;

            while let Some((address, mut state)) = queue.pop() {
                let Ok(bytes) = image.memory.range_from(address..) else {
                    continue;
                };
                let mut decoder = Decoder::with_ip(64, bytes, address, DecoderOptions::NONE);

                while decoder.can_decode() {
                    let i = decoder.decode();
                    self.steps += 1;
                    if self.mismatch || i.is_invalid() || self.steps > Self::MAX_STEPS {
                        return returned;
                    }
                    // nothing left to learn from a callee
                    if !root && self.is_complete() {
                        return returned;
                    }
                    if !visited.insert(i.ip()) {
                        break;
                    }

                    self.inspect(&i, &state, &mut info);

                    match i.flow_control() {
                        FlowControl::Next => Self::step(&i, &mut state, &mut info),
                        FlowControl::ConditionalBranch => {
                            queue.push((i.near_branch_target(), state.clone()));
                        }
                        FlowControl::UnconditionalBranch => {
                            queue.push((i.near_branch_target(), state));
                            break;
                        }
                        FlowControl::Call if Self::preserves_registers(image, &i) => {}
                        FlowControl::Call => {
                            let args = [Register::RCX, Register::RDX, Register::R8, Register::R9];
                            let relevant = args.iter().any(|r| {
                                matches!(state.get(*r), Some(Value::Name | Value::Stack(_)))
                            });
                            let mut result = None;
                            if relevant && depth > 0 {
                                let mut callee = state.clone();
                                callee.push(None);
                                result = self.follow(
                                    image,
                                    i.near_branch_target(),
                                    callee,
                                    depth - 1,
                                    false,
                                );
                            }
                            Self::after_call(&mut state, result);
                        }
                        FlowControl::IndirectCall => Self::after_call(&mut state, None),
                        FlowControl::Return => {
                            if root {
                                self.returns_this |= state.get(Register::RAX) == Some(Value::This);
                            }
                            returned.get_or_insert(state);
                            break;
                        }
                        _ => break,
                    }
                }
            }
            returned
        }

        /// Looks for the reads and comparisons that tell the constructors apart.
        fn inspect(
            &mut self,
            i: &Instruction,
            state: &TraceState,
            info: &mut InstructionInfoFactory,
        ) {
            let clears = matches!(i.mnemonic(), Mnemonic::Xor | Mnemonic::Sub)
                && i.op0_kind() == OpKind::Register
                && i.op1_kind() == OpKind::Register
                && i.op0_register() == i.op1_register();

            let info = info.info(i);
            for used in info.used_registers() {
                let read = matches!(
                    used.access(),
                    OpAccess::Read
                        | OpAccess::CondRead
                        | OpAccess::ReadWrite
                        | OpAccess::ReadCondWrite
                );
                if read && !clears {
                    match state.get(used.register()) {
                        Some(Value::FindType) => {
                            self.find_type = true;
                            // enums are not passed as 64 bit values
                            if used.register() == Register::R8 && i.mnemonic() != Mnemonic::Lea {
                                self.mismatch = true;
                            }
                        }
                        Some(Value::Fourth) => self.mismatch = true,
                        _ => {}
                    }
                }
            }

            for used in info.used_memory() {
                let base = state.get(used.base());
                let index = state.get(used.index());
                if base == Some(Value::Name) || (index == Some(Value::Name) && used.scale() == 1) {
                    match used.memory_size().size() {
                        // wide characters are also read as bytes later on when they get narrowed
                        1 if !self.wide => self.mismatch = true,
                        2 => self.wide = true,
                        _ => {}
                    }
                }
                if base == Some(Value::FindType) || index == Some(Value::FindType) {
                    self.mismatch = true;
                }
            }

            // FName has no members past this offset
            if state.get(i.memory_base()) == Some(Value::This) && i.memory_displacement64() > 8 {
                self.mismatch = true;
            }

            if i.mnemonic() == Mnemonic::Cmp {
                let size = match i.op0_kind() {
                    OpKind::Register => i.op0_register().size(),
                    _ => i.memory_size().size(),
                };
                let underscore = Some(Value::Const('_' as u64));
                if size > 1 && (0..2).any(|op| state.operand(i, op) == underscore) {
                    self.splits_number = true;
                }
            }
        }

        /// Applies the effect of an instruction to the tracked values.
        fn step(i: &Instruction, state: &mut TraceState, info: &mut InstructionInfoFactory) {
            let size = match i.op0_kind() {
                OpKind::Register => i.op0_register().size(),
                _ => i.memory_size().size(),
            };
            let op0 = (i.op_count() > 0).then(|| state.operand(i, 0)).flatten();
            let op1 = (i.op_count() > 1).then(|| state.operand(i, 1)).flatten();
            match i.mnemonic() {
                Mnemonic::Mov
                | Mnemonic::Movsxd
                | Mnemonic::Movaps
                | Mnemonic::Movups
                | Mnemonic::Movapd
                | Mnemonic::Movupd
                | Mnemonic::Movdqa
                | Mnemonic::Movdqu
                | Mnemonic::Vmovaps
                | Mnemonic::Vmovups
                | Mnemonic::Vmovdqa
                | Mnemonic::Vmovdqu => {
                    let value = match op1 {
                        Some(Value::Const(_) | Value::FindType | Value::Fourth) if size >= 4 => op1,
                        Some(_) if size >= 8 && i.mnemonic() != Mnemonic::Movsxd => op1,
                        _ => None,
                    };
                    state.store(i, value);
                }
                Mnemonic::Lea => {
                    let base = state.get(i.memory_base());
                    let index = state.get(i.memory_index());
                    let value = if let Some(slot) = state.slot(i) {
                        Some(Value::Stack(slot))
                    } else if size == 8
                        && (base == Some(Value::Name)
                            || index == Some(Value::Name) && i.memory_index_scale() == 1)
                    {
                        Some(Value::Name)
                    } else {
                        None
                    };
                    state.store(i, value);
                }
                Mnemonic::Xor | Mnemonic::Sub
                    if i.op1_kind() == OpKind::Register && i.op0_register() == i.op1_register() =>
                {
                    state.store(i, Some(Value::Const(0)));
                }
                Mnemonic::Add | Mnemonic::Sub | Mnemonic::Inc | Mnemonic::Dec | Mnemonic::And => {
                    let value = match (i.mnemonic(), op0, op1) {
                        (Mnemonic::Add, Some(Value::Stack(a)), Some(Value::Const(b))) => {
                            Some(Value::Stack(a.wrapping_add(b as i64)))
                        }
                        (Mnemonic::Sub, Some(Value::Stack(a)), Some(Value::Const(b))) => {
                            Some(Value::Stack(a.wrapping_sub(b as i64)))
                        }
                        (Mnemonic::And, Some(Value::Stack(a)), Some(Value::Const(b))) => {
                            Some(Value::Stack(a & b as i64))
                        }
                        (Mnemonic::And, _, _) | (Mnemonic::Sub, _, Some(Value::Name)) => None,
                        (_, Some(Value::Name), _) if size == 8 => Some(Value::Name),
                        (Mnemonic::Add, _, Some(Value::Name)) if size == 8 => Some(Value::Name),
                        _ => None,
                    };
                    state.store(i, value);
                }
                Mnemonic::Push => state.push(op0),
                Mnemonic::Pop => {
                    let value = state.pop();
                    state.store(i, value);
                }
                _ => {
                    let written = info
                        .info(i)
                        .used_registers()
                        .iter()
                        .filter(|used| {
                            !matches!(
                                used.access(),
                                OpAccess::None
                                    | OpAccess::Read
                                    | OpAccess::CondRead
                                    | OpAccess::NoMemAccess
                            )
                        })
                        .map(|used| used.register())
                        .collect::<Vec<_>>();
                    for register in written {
                        state.set(register, None);
                    }
                }
            }
        }

        /// Whether a call goes to `__chkstk` or `__security_check_cookie`.
        ///
        /// They are recognized by the `sub rsp, rax` after or the `xor rcx, rsp` before the call.
        fn preserves_registers(image: &Image<'_>, call: &Instruction) -> bool {
            matches!(
                image.memory.array(call.next_ip()),
                Ok([0x48, 0x2b, 0xe0] | [0x48, 0x29, 0xc4])
            ) || matches!(
                image.memory.array(call.ip() - 3),
                Ok([0x48, 0x33, 0xcc] | [0x48, 0x31, 0xe1])
            )
        }

        /// Drops what a call does not preserve.
        fn after_call(state: &mut TraceState, returned: Option<TraceState>) {
            let mut rax = None;
            if let Some(returned) = returned {
                rax = returned.get(Register::RAX);
                state.slots = returned.slots;
            }
            for register in [
                Register::RAX,
                Register::RCX,
                Register::RDX,
                Register::R8,
                Register::R9,
                Register::R10,
                Register::R11,
                Register::XMM0,
                Register::XMM1,
                Register::XMM2,
                Register::XMM3,
                Register::XMM4,
                Register::XMM5,
            ] {
                state.set(register, None);
            }
            state.set(Register::RAX, rax);
        }
    }
}

impl_resolver_singleton!(PEImage, FNameCtorWchar, |ctx| async {
    use crate::{MemoryTrait, resolvers::Context};
    use futures::join;
    use iced_x86::{Code, Decoder, DecoderOptions};
    use std::collections::HashSet;
    use wchar_ctor::WcharCtorTrace;

    // FName(wchar_t const*, EFindName) prologue
    let ctor = async {
        join_all([
            "48 89 5C 24 08 57 48 83 EC 30 48 8B D9 41 8B F8 33 C9 4C 8B DA 44 8B D1 4C 8B CA 48 85 D2 74 ?? 0F B7 02 66 85 C0",
            "48 89 5C 24 08 57 48 83 EC 30 48 8B D9 48 89 54 24 20 33 C9 41 8B F8 4C 8B D2 44 8B C9 48 85 D2 74 ?? 0F B7 02 66 85 C0",
        ].map(|p| ctx.scan(Pattern::new(p).unwrap())))
        .await
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
    };
    // code further into the constructor, for compilers that order the prologue differently
    let bodies = async {
        join_all(
            [
                // null check of the string and read of its first character
                "48 85 D2 74 ?? 0F B7 ?? 66 85 ?? 74",
                "48 85 D2 74 ?? 44 0F B7 ?? 66 45 85 ?? 74",
                "48 85 D2 74 ?? 44 0F B7 0A 31 C0 48 89 D1 66 45 85 C9 74",
                "48 85 D2 0F 84 ?? ?? ?? ?? 0F B7 02 31 C9 49 89 D1 66 85 C0 74",
                "48 85 D2 0F 84 ?? ?? ?? ?? 0F B7 02 49 89 D1 66 85 C0 74",
                // FindType getting passed on to FName::Init
                "45 8B C8 C7 44 24 28 FF FF FF FF 45 33 C0 C6 44 24 20 01 E8",
                "45 8B C8 45 33 C0 C7 44 24 28 FF FF FF FF C6 44 24 20 01 E8",
                "45 8B C8 45 33 C0 C7 44 24 28 FF FF FF FF 48 8B D9 C6 44 24 20 01 E8",
            ]
            .map(|p| ctx.scan(Pattern::new(p).unwrap())),
        )
        .await
        .concat()
    };
    let strings = async {
        let strings = ["TGPUSkinVertexFactoryUnlimited\0", "MovementComponent0\0"];
        join_all(strings.iter().map(|s| ctx.scan(util::utf16_pattern(s)))).await
    };
    let patterns = async {
        ctx.scan(Pattern::new("EB 07 48 8D 15 ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? 41 B8 01 00 00 00 E8 | ?? ?? ?? ??").unwrap()).await
    };
    let (ctor, bodies, patterns, strings) = join!(ctor, bodies, patterns, strings);

    let bodies = bodies.iter().filter_map(|a| {
        let f = ctx.image().get_root_function(*a).ok()??.range.start;
        (f..f + 0x80).contains(a).then_some(f)
    });
    let calls = patterns
        .iter()
        .filter_map(|a| ctx.image().memory.rip4(*a).ok());

    // the char overload and unrelated functions match as well, so check what each candidate does
    let candidates = ctor
        .iter()
        .copied()
        .chain(bodies)
        .chain(calls)
        .collect::<HashSet<_>>()
        .into_iter()
        .filter(|f| WcharCtorTrace::check(ctx.image(), *f))
        .collect::<Vec<_>>();
    if !candidates.is_empty() {
        return Ok(Self(ensure_one(candidates)?));
    }

    #[derive(Clone, Copy)]
    enum Tag {
        Direct,
        FirstCall,
    }

    let refs = join_all(strings.iter().flatten().flat_map(|s| {
        [
            (
                Tag::FirstCall,
                format!("48 8d 15 X0x{s:x} 4c 8d 05 ?? ?? ?? ?? 41 b1 01 e8 | ?? ?? ?? ??"),
            ),
            (
                Tag::Direct,
                format!("48 8d 15 X0x{s:x} 48 8d 0d ?? ?? ?? ?? e8 | ?? ?? ?? ??"),
            ),
            (
                Tag::Direct,
                format!(
                    "41 b8 01 00 00 00 48 8d 15 X0x{s:x} 48 8d 0d ?? ?? ?? ?? e9 | ?? ?? ?? ??"
                ),
            ),
        ]
        .into_iter()
        .map(|(t, p)| ctx.scan_tagged2(t, Pattern::new(p).unwrap()))
    }))
    .await;

    Ok(Self(try_ensure_one(
        refs.iter()
            .flatten()
            .map(|(tag, address)| {
                let f = ctx.image().memory.rip4(*address)?;
                match tag {
                    Tag::Direct => Ok(f),
                    Tag::FirstCall => {
                        let bytes = ctx.image().memory.range(f..f + 0x200)?;
                        let mut decoder = Decoder::with_ip(64, bytes, f, DecoderOptions::NONE);

                        decoder
                            .iter()
                            .find_map(|i| {
                                (i.code() == Code::Call_rel32_64)
                                    .then_some(i.memory_displacement64())
                            })
                            .context("did not find CALL instruction")
                    }
                }
            })
            .filter(|f| {
                f.as_ref()
                    .is_ok_and(|f| WcharCtorTrace::check(ctx.image(), *f))
            }),
    )?))
});

/// Can be either of the following:
/// `public: class FString __cdecl FName::ToString(void) const`
/// `public: void __cdecl FName::ToString(class FString &) const`
///
/// They take the same arguments and either can be used as long as the return value isn't used.
///
/// !! Be aware anyone try play with this code in Linux, they're different and you should stick with the
/// second one.
///
#[derive(Debug, PartialEq)]
#[cfg_attr(
    feature = "serde-resolvers",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct FNameToString(pub u64);
impl_resolver_singleton!(collect, FNameToString);

impl_resolver_singleton!(ElfImage, FNameToString, |ctx| async {
    // From 4.23 on both parts of the name are read before the string is resized.
    //   shr esi, 6             length of the name
    //   cmp dword [this+4], 0  number
    //   je ...
    //   add esi, 6             room for the number
    let resizes = join_all(
        [
            "c1 ee 06 41 83 01111??? 04 00 0f 84 ?? ?? ?? ?? |",
            "c1 ee 06 41 83 01111??? 04 00 74 ?? |",
        ]
        .map(|p| ctx.scan(Pattern::new(p).unwrap())),
    )
    .await
    .into_iter()
    .flatten()
    .filter(|address| {
        ctx.image()
            .memory
            .range(*address..*address + 6)
            .is_ok_and(|bytes| bytes.windows(3).any(|b| b == [0x83, 0xc6, 0x06]))
    })
    .collect::<Vec<_>>();
    if !resizes.is_empty() {
        return Ok(Self(ensure_one(util::root_functions(ctx, &resizes)?)?));
    }

    // Older versions resize the string after measuring its length.
    //   add eax, 6                 room for the number
    //   mov dword [out+8], 0
    //   cmp dword [out+0xc], eax
    let resizes = join_all(
        [
            "83 c0 06 | c7 01000??? 08 00 00 00 00 39 01000??? 0c",
            "83 c0 06 | 41 c7 01000??? 08 00 00 00 00 41 39 01000??? 0c",
            "83 c0 06 | 41 c7 44 24 08 00 00 00 00 41 39 44 24 0c",
        ]
        .map(|p| ctx.scan(Pattern::new(p).unwrap())),
    )
    .await
    .concat();
    // The overload that returns a string has `out` in rdi.
    let fills_argument = |address: &u64| {
        let img = ctx.image();
        let bytes = img.memory.range(*address..*address + 3).ok()?;
        //   mov out, rsi
        let copy = match bytes {
            [0x41, _, modrm] => [0x49, 0x89, 0xf0 | modrm & 7],
            [_, modrm, _] => [0x48, 0x89, 0xf0 | modrm & 7],
            _ => return None,
        };
        let start = img.get_root_function(*address).ok()??.range.start;
        let bytes = img.memory.range(start..*address).ok()?;
        bytes.windows(3).any(|b| b == copy).then_some(start)
    };
    if let Ok(function) = ensure_one(resizes.iter().filter_map(fills_argument)) {
        return Ok(Self(function));
    }

    let strings = ctx.scan(util::utf16_pattern("SkySphereMesh\0")).await;
    let str_addr = ensure_one(strings)?;
    let pattern = Pattern::new(format!(
        "e8 | ?? ?? ?? ?? 49 8b 5f 10 48 8d 7c 24 30 be 0x{str_addr:08x}"
    ))
    .unwrap();
    let refs = ctx.scan(pattern).await;
    Ok(Self(try_ensure_one(
        refs.into_iter().map(|a| Ok(ctx.image().memory.rip4(a)?)),
    )?))
});

/// What a register holds while a possible `FName::ToString` is followed.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Held {
    Other,
    This,
    Out,
    /// An argument that `FName::ToString` doesn't have.
    Unset,
}

/// What a possible `FName::ToString` does with its `this` and `FString*` arguments.
#[derive(Debug, Default)]
struct NameToStringBody {
    /// Reads `FName::Number`.
    reads_number: bool,
    /// Adds the 6 characters that are reserved for a number suffix.
    /// This is 7 if the terminator is added in the same step.
    reserves_suffix: bool,
    /// Returns the `FString*` that was passed in.
    returns_out: bool,
    /// Direct calls and tail jumps, with what they pass in rcx and rdx.
    calls: Vec<(u64, Held, Held)>,
}

impl NameToStringBody {
    fn read(img: &Image<'_>, function: u64) -> Option<Self> {
        const MAX_INSTRUCTIONS: usize = 1500;
        const RAX: usize = 0;
        const RCX: usize = 1;
        const RDX: usize = 2;
        const VOLATILE: [usize; 7] = [RAX, RCX, RDX, 8, 9, 10, 11];

        // some protected games move functions and leave a jump at the original address
        let bytes = img.memory.range_from(function..).ok()?;
        let first = Decoder::with_ip(64, bytes, function, DecoderOptions::NONE).decode();
        let function = match first.code() {
            Code::Jmp_rel32_64 => first.near_branch_target(),
            _ => function,
        };

        let root = |ip| Some(img.get_root_function(ip).ok()??.range.start);
        let known = root(function);
        if known.is_some_and(|start| start != function) {
            return None;
        }
        // without unwind info, treat short jumps as staying in the function
        let is_inside = |ip| match known {
            Some(_) => root(ip) == known,
            None => (function..function + 0x400).contains(&ip),
        };

        let mut body = Self::default();
        let mut held = [Held::Other; 16];
        held[RCX] = Held::This;
        held[RDX] = Held::Out;
        held[8] = Held::Unset;
        held[9] = Held::Unset;

        let mut visited = HashSet::new();
        let mut paths = vec![(function, held)];
        while let Some((start, mut held)) = paths.pop() {
            let bytes = img.memory.range_from(start..).ok()?;
            let mut last = Instruction::default();
            for inst in &mut Decoder::with_ip(64, bytes, start, DecoderOptions::NONE) {
                if inst.is_invalid() || visited.len() > MAX_INSTRUCTIONS {
                    return None;
                }
                if !visited.insert(inst.ip()) {
                    break;
                }

                let previous = std::mem::replace(&mut last, inst);
                let is_stack_probe = previous.code() == Code::Mov_r32_imm32
                    && previous.op0_register() == Register::EAX;
                let is_cookie_check = previous.mnemonic() == Mnemonic::Xor
                    && previous.op1_register() == Register::RSP;
                let is_near = inst.op0_kind() == OpKind::NearBranch64;
                let target = inst.near_branch_target();
                match inst.flow_control() {
                    FlowControl::Next => {}
                    // these keep the registers
                    FlowControl::Call if is_stack_probe || is_cookie_check => continue,
                    FlowControl::Call | FlowControl::IndirectCall => {
                        if is_near {
                            body.calls.push((target, held[RCX], held[RDX]));
                        }
                        VOLATILE.iter().for_each(|r| held[*r] = Held::Other);
                        continue;
                    }
                    FlowControl::ConditionalBranch => {
                        if is_inside(target) {
                            paths.push((target, held));
                        }
                        continue;
                    }
                    FlowControl::UnconditionalBranch if is_near => {
                        if is_inside(target) {
                            paths.push((target, held));
                        } else {
                            body.calls.push((target, held[RCX], held[RDX]));
                        }
                        break;
                    }
                    FlowControl::Return => {
                        body.returns_out |= held[RAX] == Held::Out;
                        break;
                    }
                    _ => break,
                }

                let is_unset =
                    |r: Register| r.is_gpr() && held[r.full_register().number()] == Held::Unset;
                let base = inst.memory_base();
                let from = inst.op1_register();
                if is_unset(base) || is_unset(from) && from != inst.op0_register() {
                    return None;
                }

                let offset = inst.memory_displacement64();
                let is_lea = inst.mnemonic() == Mnemonic::Lea;
                if base.is_gpr64() && held[base.number()] == Held::This && !is_lea {
                    // a const function can only read the 2 or 3 integers in an FName
                    let is_write = inst.op0_kind() == OpKind::Memory
                        && !matches!(inst.mnemonic(), Mnemonic::Cmp | Mnemonic::Test);
                    let is_indexed = inst.memory_index() != Register::None;
                    if is_write || is_indexed || !matches!(offset, 0 | 4 | 8) {
                        return None;
                    }
                    body.reads_number |= offset != 0 && inst.memory_size().size() == 4;
                }

                let written = inst.op0_register();
                let added = match inst.mnemonic() {
                    Mnemonic::Lea if inst.memory_index() == Register::None => Some(offset),
                    Mnemonic::Add if written.is_gpr() => inst.try_immediate(1).ok(),
                    _ => None,
                };
                body.reserves_suffix |= matches!(added, Some(6 | 7));

                let is_read_only = matches!(
                    inst.mnemonic(),
                    Mnemonic::Cmp | Mnemonic::Test | Mnemonic::Push
                );
                if written.is_gpr() && !is_read_only {
                    held[written.full_register().number()] =
                        if inst.mnemonic() == Mnemonic::Mov && from.is_gpr64() {
                            held[from.number()]
                        } else {
                            Held::Other
                        };
                }
            }
        }
        Some(body)
    }

    /// Fills the string, either with the number suffix or by leaving that to `AppendString` like old versions do.
    fn is_filling(&self, img: &Image<'_>) -> bool {
        let passes_out = |&(_, rcx, rdx): &(u64, Held, Held)| rcx == Held::Out || rdx == Held::Out;
        let calls_append_string = |&(callee, rcx, rdx): &(u64, Held, Held)| {
            (rcx, rdx) == (Held::This, Held::Out)
                && Self::read(img, callee).is_some_and(|b| b.reads_number)
        };
        self.reserves_suffix
            && self.calls.iter().any(passes_out)
            && (self.reads_number || self.calls.iter().any(calls_append_string))
    }
}

/// The overloads of `FName::ToString` that write to an FString.
#[derive(Debug, Clone, Copy, PartialEq)]
enum NameToStringOverload {
    /// `FString FName::ToString() const`
    Returning,
    /// `void FName::ToString(FString&) const`
    Filling,
}

/// Checks that a function is one of the overloads that write to an FString.
/// Both reserve room for a number suffix, which `AppendString`, `GetPlainNameString` and the string builder overloads don't.
fn name_to_string_overload(img: &Image<'_>, function: u64) -> Option<NameToStringOverload> {
    let body = NameToStringBody::read(img, function)?;
    if !body.returns_out {
        return body
            .is_filling(img)
            .then_some(NameToStringOverload::Filling);
    }
    let calls_filling = |&(callee, rcx, rdx): &(u64, Held, Held)| {
        rcx == Held::This
            && (rdx == Held::Out || body.reads_number)
            && NameToStringBody::read(img, callee).is_some_and(|b| b.is_filling(img))
    };
    (body.is_filling(img) || body.calls.iter().any(calls_filling))
        .then_some(NameToStringOverload::Returning)
}

/// Scans for calls and keeps the targets that are an overload of `FName::ToString`.
async fn scan_name_to_string_calls(ctx: &AsyncContext<'_>, patterns: &[&str]) -> Vec<u64> {
    let calls = join_all(patterns.iter().map(|p| ctx.scan(Pattern::new(p).unwrap()))).await;
    let targets: HashSet<u64> = calls
        .into_iter()
        .flatten()
        .filter_map(|a| ctx.image().memory.rip4(a).ok())
        .collect();
    targets
        .into_iter()
        .filter(|f| name_to_string_overload(ctx.image(), *f).is_some())
        .collect()
}

impl_resolver_singleton!(PEImage, FNameToString, |ctx| async {
    use crate::resolvers::Context;
    use futures::join;

    let string = async {
        // Each string is used by a function that converts an FName to an FString.
        // They are in Core, CoreUObject and the animation nodes.
        let strings = [
            "------- Log console command usage\0",
            "Attempting to load an instance of a transient class from disk",
            "  DrivingBone: %s\nDriven",
        ];
        let strings = join_all(strings.map(|s| ctx.scan(util::utf16_pattern(s)))).await;
        let refs = join_all(
            (strings.iter().flatten())
                .map(|s| ctx.scan(Pattern::new(format!("4? 8d ?? X0x{s:x}")).unwrap())),
        )
        .await
        .concat();
        let functions: HashSet<u64> = refs
            .iter()
            .filter_map(|r| ctx.image().get_root_function(*r).ok()?)
            .map(|f| f.range.start)
            .collect();

        // the other functions can still be used if one can't be followed
        functions
            .into_iter()
            .filter_map(|f| util::find_calls(ctx.image(), f).ok())
            .flatten()
            .map(|c| c.callee)
            .collect::<HashSet<u64>>()
    };

    let (fstring, void, string) = join!(
        ctx.resolve(FNameToStringFString::resolver()),
        ctx.resolve(FNameToStringVoid::resolver()),
        string,
    );

    let mut candidates = string;
    candidates.extend(fstring.map(|r| r.0));
    candidates.extend(void.map(|r| r.0));

    let overloads: Vec<_> = candidates
        .into_iter()
        .filter_map(|f| Some((name_to_string_overload(ctx.image(), f)?, f)))
        .collect();

    // there is only one of each, so finding more means that something else was matched
    let find = |overload| -> Result<Option<u64>> {
        let found = overloads.iter().filter(|(o, _)| *o == overload);
        let found: Vec<u64> = found.map(|(_, f)| *f).collect();
        (!found.is_empty()).then(|| ensure_one(found)).transpose()
    };
    let returning = find(NameToStringOverload::Returning)?;
    let filling = find(NameToStringOverload::Filling)?;

    Ok(Self(
        returning
            .or(filling)
            .context("expected at least one value")?,
    ))
});

/// public: void __cdecl FName::ToString(class FString &) const
#[derive(Debug, PartialEq)]
#[cfg_attr(
    feature = "serde-resolvers",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct FNameToStringVoid(pub u64);
impl_resolver_singleton!(all, FNameToStringVoid, |ctx| async {
    let patterns = [
        "E8 | ?? ?? ?? ?? ?? 01 00 00 00 ?? 39 ?? 48 0F 8E",
        "E8 | ?? ?? ?? ?? BD 01 00 00 00 41 39 6E ?? 0F 8E",
        "E8 | ?? ?? ?? ?? 48 8B 4C 24 ?? 8B FD 48 85 C9",
    ];

    Ok(FNameToStringVoid(ensure_one(
        scan_name_to_string_calls(ctx, &patterns).await,
    )?))
});

/// public: class FString __cdecl FName::ToString(void) const
#[derive(Debug, PartialEq)]
#[cfg_attr(
    feature = "serde-resolvers",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct FNameToStringFString(pub u64);
impl_resolver_singleton!(all, FNameToStringFString, |ctx| async {
    let patterns =
        ["48 8b 48 ?? 48 89 4c 24 ?? 48 8d 4c 24 ?? e8 | ?? ?? ?? ?? 83 7c 24 ?? 00 48 8d"];

    Ok(FNameToStringFString(ensure_one(
        scan_name_to_string_calls(ctx, &patterns).await,
    )?))
});

/// FNamePool: resolved address of the global FName storage.
///
/// On UE 4.23+ this is the FNamePool struct's static address. On pre-4.23
/// this is the address of the static pointer to
/// `TStaticIndirectArrayThreadSafeRead<FNameEntry>` (i.e. `&GNames`).
/// Consumers branch on the engine version to interpret the value correctly.
#[derive(Debug, PartialEq)]
#[cfg_attr(
    feature = "serde-resolvers",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct FNamePool(pub u64);
impl_resolver_singleton!(all, FNamePool, |ctx| async {
    use futures::join;
    use std::collections::HashSet;

    // post-4.23 FNamePool::FNamePool
    let post = async {
        let body = async {
            let body_matches: Vec<u64> = join_all([
                ctx.scan(Pattern::new("4? 89 ?? 08 41 b8 00 00 01 00").unwrap()),
                ctx.scan(Pattern::new("4? 8d 4? 08 41 b8 08 00 01 00").unwrap()),
            ])
            .await
            .into_iter()
            .flatten()
            .collect();
            let body_fns: HashSet<u64> = util::root_functions(ctx, &body_matches)?
                .into_iter()
                .collect();

            let caller_sites: Vec<u64> = join_all(body_fns.iter().flat_map(|f| {
                [
                    ctx.scan(Pattern::new(format!("e8 X0x{f:X}")).unwrap()),
                    ctx.scan(Pattern::new(format!("e9 X0x{f:X}")).unwrap()),
                ]
            }))
            .await
            .into_iter()
            .flatten()
            .collect();
            let caller_fns: HashSet<u64> = util::root_functions(ctx, &caller_sites)?
                .into_iter()
                .collect();

            Ok::<HashSet<u64>, ResolveError>(body_fns.union(&caller_fns).copied().collect())
        };

        let strings = async {
            let strs = [
                "\0ByteProperty\0",
                "\0IntProperty\0",
                "\0BoolProperty\0",
                "\0FloatProperty\0",
            ];
            let str_addrs: Vec<Vec<u64>> =
                join_all(strs.iter().map(|s| ctx.scan(util::utf8_pattern(s))))
                    .await
                    .into_iter()
                    .map(|matches| matches.into_iter().map(|a| a + 1).collect())
                    .collect();
            let xrefs: Vec<Vec<u64>> =
                join_all(str_addrs.iter().map(|addrs| util::scan_xrefs(ctx, addrs))).await;
            let fn_groups: Vec<HashSet<u64>> = xrefs
                .iter()
                .map(|rs| util::root_functions(ctx, rs).map(|fs| fs.into_iter().collect()))
                .collect::<Result<_>>()?;
            Ok::<HashSet<u64>, ResolveError>(
                fn_groups
                    .into_iter()
                    .reduce(|a, b| a.intersection(&b).copied().collect())
                    .unwrap_or_default(),
            )
        };

        let (body_set, str_set) = join!(body, strings);
        let mut candidates = body_set?;
        candidates.extend(str_set?);

        let shapes = [
            "48 8d 0d [ ?? ?? ?? ?? ] e8 [ ?? ?? ?? ?? ] c6 05 ?? ?? ?? ?? 01",
            "48 8d 0d [ ?? ?? ?? ?? ] e8 [ ?? ?? ?? ?? ] ?? ?? ?? c6 05 ?? ?? ?? ?? 01",
        ];
        let pool_matches = join_all(
            shapes
                .iter()
                .map(|s| ctx.scan_tagged((), Pattern::new(s).unwrap())),
        )
        .await;

        let mut pool_addrs: HashSet<u64> = HashSet::new();
        for (_, pattern, addresses) in &pool_matches {
            for a in addresses {
                let Some(caps) = ctx.image().memory.captures(pattern, *a)? else {
                    continue;
                };
                if candidates.contains(&caps[1].rip()) {
                    pool_addrs.insert(caps[0].rip());
                }
            }
        }
        ensure_one(pool_addrs)
    };

    // pre-4.23 GNames getter
    let gnames = async {
        let matches: Vec<u64> = join_all([
            ctx.scan(
                Pattern::new("48 83 EC 28 48 8B 05 | ?? ?? ?? ?? 48 85 C0 75 ?? B9 08 04 00 00")
                    .unwrap(),
            ),
            ctx.scan(
                Pattern::new("48 83 EC 28 48 8B 05 | ?? ?? ?? ?? 48 85 C0 75 ?? B9 08 08 00 00")
                    .unwrap(),
            ),
        ])
        .await
        .into_iter()
        .flatten()
        .collect();
        try_ensure_one(matches.into_iter().map(|a| Ok(ctx.image().memory.rip4(a)?)))
    };

    let (post_result, gnames_result) = join!(post, gnames);
    Ok(Self(post_result.or(gnames_result)?))
});

/// StaticFNameConst
#[derive(Debug, PartialEq)]
#[cfg_attr(
    feature = "serde-resolvers",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct StaticFNameConst(pub u64);
impl_resolver_singleton!(all, StaticFNameConst, |ctx| async {
    let strings = util::string_pattern(ctx, "GLSL_ES3_1_ANDROID\0").await;
    let str_addr = ensure_one(strings)?;
    let refs = join_all(
        [
            // pre-5.7 FName(.., FNAME_Add)
            format!("41 b8 01 00 00 00 48 8d 15 X0x{str_addr:08x} 48 8d 0d | ?? ?? ?? ?? e9"),
            // 5.7+ FName(..)
            format!("48 8d 15 X0x{str_addr:08x} 48 8d 0d | ?? ?? ?? ?? e9"),
        ]
        .map(|p| ctx.scan(Pattern::new(p).unwrap())),
    )
    .await
    .concat();
    match refs.len() {
        0 => Err(ResolveError::new_msg("expected at least one value")),
        _ => Ok(StaticFNameConst(ctx.image().memory.rip4(refs[0])?)),
    }
});
