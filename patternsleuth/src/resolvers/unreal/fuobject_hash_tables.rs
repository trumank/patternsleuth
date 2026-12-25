use std::{collections::BTreeSet, fmt::Debug, str::FromStr};

use futures::future::join_all;

use patternsleuth_scanner::Pattern;

use crate::{
    MemoryTrait,
    resolvers::{self, impl_resolver, impl_resolver_singleton},
};

/// public: static class FUObjectHashTables & __cdecl FUObjectHashTables::Get(void)
#[derive(Debug, PartialEq)]
#[cfg_attr(
    feature = "serde-resolvers",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct FUObjectHashTablesGet(pub u64);
impl_resolver_singleton!(collect, FUObjectHashTablesGet);

/// The static FUObjectHashTables that FUObjectHashTables::Get returns
#[derive(Debug, PartialEq)]
#[cfg_attr(
    feature = "serde-resolvers",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct FUObjectHashTablesSingleton(pub u64);
impl_resolver_singleton!(collect, FUObjectHashTablesSingleton);

/// Functions that construct an FUObjectHashTables
#[derive(Debug, PartialEq)]
#[cfg_attr(
    feature = "serde-resolvers",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct FUObjectHashTablesUsers {
    pub constructors: BTreeSet<u64>,
    /// Functions that call a constructor or have it inlined, which includes Get
    pub users: BTreeSet<u64>,
}
impl FromStr for FUObjectHashTablesUsers {
    type Err = resolvers::ResolveError;
    fn from_str(_s: &str) -> std::result::Result<Self, Self::Err> {
        Err(resolvers::ResolveError::new_msg("unimplemented"))
    }
}
impl_resolver!(collect, FUObjectHashTablesUsers);

/// Calls to FUObjectHashTables::Get
const CALLS: [&str; 8] = [
    "48 89 5C 24 08 48 89 6C 24 10 48 89 74 24 18 57 48 83 EC 40 41 0F B6 F9 49 8B D8 48 8B F2 48 8B E9 E8 | ?? ?? ?? ?? 44 8B 84 24 80 00 00 00 4C 8B CB 44 ?? ?? 24 ?? 48 8B D5 44 ?? 44 24 ?? ?? ?? ?? ?? ?? 44 ?? ?? 44 ?? ?? ?? ?? ?? 44 ?? ?? 24 ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? 48",
    "48 89 5C 24 08 48 89 74 24 10 4C 89 44 24 18 57 48 83 EC 40 41 0F B6 D9 48 8B FA 48 8B F1 E8 | ?? ?? ?? ?? 44 8B 84 24 80 00 00 00 48 8B D6 ?? 8B ?? 24 ?? 48 8B C8 ?? ?? ?? 24 ?? ?? ?? ?? ?? ?? 44 89 44 24 ?? 44 0F B6 44 24 70 44 ?? ?? 24 ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? 48 8B",
    "48 89 5C 24 08 48 89 6C 24 10 48 89 74 24 18 57 48 83 EC 40 41 0F B6 F9 49 8B D8 48 8B F2 48 8B E9 E8 | ?? ?? ?? ?? 44 8B 44 24 78 4C 8B CB 44 89 44 24 38 48 8B D5 44 8B 44 24 70 48 8B C8 44 89 44 24 30 4C 8B C6 C6 44 24 28 00 40 88 7C 24 20 E8 ?? ?? ?? ?? 48 8B 5C 24 50 48 8B 6C 24 58 48 8B 74 24 60",
    "e8 | ?? ?? ?? ?? 45 33 ff 48 8b f0 33 c0 f0 44 0f b1 3d",
    "cc 48 83 ec 28 e8 | ?? ?? ?? ?? 48 8b c8 48 83 c4 28 48 ff",
    "cc cc cc cc cc cc cc 48 83 ec 28 e8 | ?? ?? ?? ?? 48 8b 80 ?? 01 00 00 90 48",
    "89 ?? c8 4d 89 ?? c0 e8 | ?? ?? ?? ?? 4c 8b ?? 44 8b",
    // linux pattern
    "0f 84 ?? ?? ?? ?? e8 | ?? ?? ?? ?? 84 c0 74 18 e8 ?? ?? ?? ?? 84 c0 74 0f b0 01 89 44 24 0c 31 c0 48 89 44 24 10 eb",
];

impl_resolver_singleton!(ElfImage, FUObjectHashTablesGet, |ctx| async {
    if let Ok((get, _)) = resolvers::ensure_one(elf_getters(ctx).await) {
        return Ok(Self(get));
    }
    let res = join_all(CALLS.iter().map(|p| ctx.scan(Pattern::new(p).unwrap()))).await;

    Ok(Self(resolvers::try_ensure_one(res.iter().flatten().map(
        |a| -> resolvers::Result<_> { Ok(ctx.image().memory.rip4(*a)?) },
    ))?))
});

/// Functions that construct static tables on the first call, and the tables they return
/// This is how Get looks up to 4.24, where the constructor is inlined.
#[cfg(feature = "image-elf")]
async fn elf_getters(ctx: &resolvers::AsyncContext<'_>) -> BTreeSet<(u64, u64)> {
    let img = ctx.image();
    //   mov edi, FUObjectHashTables::~FUObjectHashTables
    //   mov esi, Singleton
    //   mov edx, __dso_handle
    //   call __cxa_atexit
    let pattern = Pattern::new("bf ?? ?? ?? ?? be | ?? ?? ?? ?? ba ?? ?? ?? ?? e8").unwrap();
    let find_getter = |address: u64| {
        let tables = img.memory.u32_le(address).ok()?;
        let function = img.get_root_function(address).ok()??.range;
        let bytes = img.memory.range(function.clone()).ok()?;
        //   mov eax, Singleton
        let is_returned = bytes
            .windows(5)
            .any(|w| w[0] == 0xb8 && w[1..] == tables.to_le_bytes());
        if !is_returned {
            return None;
        }
        // The constructor starts after the guard was acquired.
        //   test eax, eax
        //   je
        let is_start = |w: &[u8]| matches!(w, [0x85, 0xc0, 0x74, _] | [0x85, 0xc0, 0x0f, 0x84]);
        bytes[..(address - function.start) as usize]
            .windows(4)
            .enumerate()
            .filter(|(_, w)| is_start(w))
            .any(|(offset, _)| {
                let start = function.start + offset as u64;
                hash_tables::are_constructed_after(img, start) == Some(tables as u64)
            })
            .then_some((function.start, tables as u64))
    };
    ctx.scan(pattern)
        .await
        .into_iter()
        .filter_map(find_getter)
        .collect()
}

impl_resolver_singleton!(ElfImage, FUObjectHashTablesSingleton, |ctx| async {
    use std::collections::HashMap;

    // The first call to Get constructs the static and registers its destructor.
    //   mov edi, Singleton
    //   call FUObjectHashTables::FUObjectHashTables
    //   mov edi, FUObjectHashTables::~FUObjectHashTables
    //   mov esi, Singleton
    //   mov edx, __dso_handle
    //   call __cxa_atexit
    let img = ctx.image();
    let mut statics = HashMap::<_, usize>::new();
    for address in ctx
        .scan(
            Pattern::new(
                "bf ?? ?? ?? ?? e8 | ?? ?? ?? ?? bf ?? ?? ?? ?? be ?? ?? ?? ?? ba ?? ?? ?? ?? e8",
            )
            .unwrap(),
        )
        .await
    {
        let object = img.memory.u32_le(address - 5)?;
        if object == img.memory.u32_le(address + 10)? {
            *statics
                .entry((object as u64, img.memory.rip4(address)?))
                .or_default() += 1;
        }
    }
    // Get is inlined, so several functions construct the tables.
    let tables = statics
        .into_iter()
        .filter(|((_, constructor), calls)| {
            *calls > 1 && hash_tables::are_constructed_after(img, *constructor).is_some()
        })
        .map(|((object, _), _)| object);
    let getters = elf_getters(ctx).await;
    let returned = getters.into_iter().map(|(_, tables)| tables);
    Ok(Self(resolvers::ensure_one(tables.chain(returned))?))
});

impl_resolver!(ElfImage, FUObjectHashTablesUsers, |_ctx| async {
    resolvers::bail_out!("ElfImage unimplemented");
});

impl_resolver!(PEImage, FUObjectHashTablesUsers, |ctx| async {
    let img = ctx.image();
    let root_function = |address| match img.get_root_function(address) {
        Ok(Some(f)) => Some(f.range.start),
        _ => None,
    };

    // The log strings of UObjectHash.cpp are of no use here, as shipping builds never refer to them.
    // The tables start with an FCriticalSection, which gets a spin count of 4000.
    let spin_counts = ctx.scan(Pattern::new("ba a0 0f 00 00").unwrap()).await;
    let (constructors, mut users): (BTreeSet<_>, BTreeSet<_>) = spin_counts
        .into_iter()
        .filter(|address| hash_tables::are_constructed_after(img, *address).is_some())
        .filter_map(root_function)
        .partition(|f| hash_tables::is_constructor(img, *f));
    let calls = join_all(
        constructors
            .iter()
            .map(|f| ctx.scan(Pattern::new(format!("e8 X0x{f:X}")).unwrap())),
    )
    .await;
    users.extend(calls.into_iter().flatten().filter_map(root_function));

    Ok(Self {
        constructors,
        users,
    })
});

impl_resolver_singleton!(PEImage, FUObjectHashTablesGet, |ctx| async {
    use std::collections::HashSet;

    let img = ctx.image();
    let tables = ctx.resolve(FUObjectHashTablesUsers::resolver()).await?;
    if !tables.users.is_empty() {
        // Nothing is left to find if the compiler inlined every call to Get.
        return Ok(Self(resolvers::ensure_one(
            tables
                .users
                .iter()
                .copied()
                .filter(|f| hash_tables::is_get(img, *f)),
        )?));
    }

    // Some games changed the containers, or have a protected constructor.
    // Those need a known call to Get, and are checked by what the function and its callers do.
    let calls = join_all(CALLS.iter().map(|p| ctx.scan(Pattern::new(p).unwrap()))).await;
    let functions: HashSet<_> = calls
        .into_iter()
        .flatten()
        .filter_map(|address| img.memory.rip4(address).ok())
        .filter(|f| hash_tables::is_static_getter(img, *f))
        .collect();
    let calls = join_all(
        functions
            .iter()
            .map(|f| ctx.scan(Pattern::new(format!("e8 X0x{f:X}")).unwrap())),
    )
    .await;

    Ok(Self(resolvers::ensure_one(
        functions
            .iter()
            .zip(calls)
            .filter(|(_, calls)| hash_tables::are_results_locked(img, calls))
            .map(|(f, _)| *f),
    )?))
});

impl_resolver_singleton!(PEImage, FUObjectHashTablesSingleton, |ctx| async {
    use std::collections::HashMap;

    let img = ctx.image();
    let tables = ctx.resolve(FUObjectHashTablesUsers::resolver()).await?;
    let mut statics = HashMap::<u64, usize>::new();
    for f in tables.users.iter().chain(&tables.constructors) {
        for address in hash_tables::constructed_statics(img, *f, &tables.constructors) {
            *statics.entry(address).or_default() += 1;
        }
    }
    let get = ctx.resolve(FUObjectHashTablesGet::resolver()).await.ok();
    let returned = get.and_then(|get| hash_tables::returned_static(img, get.0));

    // Where Get is inlined, several functions construct the same static.
    // One that only a single function constructs is of some other class, unless Get returns it.
    let inlined = statics
        .into_iter()
        .filter(|(_, functions)| *functions > 1)
        .map(|(address, _)| address);
    Ok(Self(resolvers::ensure_one(inlined.chain(returned))?))
});

#[cfg_attr(not(feature = "image-pe"), allow(dead_code))]
mod hash_tables {
    use std::collections::{BTreeSet, HashMap, HashSet};

    use iced_x86::{
        Decoder, DecoderOptions, FlowControl, Instruction, InstructionInfoFactory, Mnemonic,
        OpAccess, OpKind, Register,
    };

    use crate::{
        Image, MemoryTrait,
        disassemble::{Control, disassemble, disassemble_single},
    };

    /// Register and where it was last written, or `None` for absolute addresses
    type Base = Option<(Register, u64)>;
    /// Offset from a base
    type Place = (Base, u64);

    /// First argument of a function
    const THIS: Place = (Some((Register::RCX, 0)), 0);
    /// Spin count of every FCriticalSection
    const SPIN_COUNT: Place = (None, 4000);

    /// Longer functions are not read.
    const MAX_INSTRUCTIONS: usize = 5000;

    /// Follows what the registers point to
    #[derive(Clone, Default)]
    struct Registers(HashMap<Register, Place>);
    impl Registers {
        fn get(&self, register: Register) -> Place {
            let register = register.full_register();
            let initial = (Some((register, 0)), 0);
            self.0.get(&register).copied().unwrap_or(initial)
        }
        fn forget(&mut self, register: Register, ip: u64) {
            let register = register.full_register();
            self.0.insert(register, (Some((register, ip)), 0));
        }
        fn step(
            &mut self,
            inst: &Instruction,
            info: &mut InstructionInfoFactory,
            writes: &mut Writes,
        ) {
            let is_write = |access| {
                use OpAccess::*;
                matches!(access, Write | CondWrite | ReadWrite | ReadCondWrite)
            };
            let place = |base: Register, offset: u64| match base {
                Register::None => (None, offset),
                base => {
                    let (base, start) = self.get(base);
                    (base, start.wrapping_add(offset))
                }
            };
            let info = info.info(inst);

            for memory in info.used_memory() {
                if is_write(memory.access()) && memory.index() == Register::None {
                    let (base, start) = place(memory.base(), memory.displacement());
                    let size = memory.memory_size().size() as u64;
                    writes.0.entry(base).or_default().push((start, size));
                }
            }

            let value = match (inst.mnemonic(), inst.op1_kind()) {
                (Mnemonic::Lea, _) if inst.is_ip_rel_memory_operand() => {
                    Some((None, inst.ip_rel_memory_address()))
                }
                (Mnemonic::Lea, _)
                    if inst.memory_base() != Register::None
                        && inst.memory_index() == Register::None =>
                {
                    Some(place(inst.memory_base(), inst.memory_displacement64()))
                }
                (Mnemonic::Mov, OpKind::Register) => Some(self.get(inst.op1_register())),
                (Mnemonic::Mov, OpKind::Immediate32) => Some((None, inst.immediate(1))),
                _ => None,
            };
            for register in info.used_registers() {
                if is_write(register.access()) {
                    self.forget(register.register(), inst.ip());
                }
            }
            if let Some(value) = value
                && inst.op0_kind() == OpKind::Register
            {
                self.0.insert(inst.op0_register().full_register(), value);
            }

            if matches!(
                inst.flow_control(),
                FlowControl::Call | FlowControl::IndirectCall
            ) {
                use Register::*;
                for register in [RAX, RCX, RDX, R8, R9, R10, R11] {
                    self.forget(register, inst.ip());
                }
            }
        }
    }

    /// Offset and size of every write, grouped by base
    #[derive(Default)]
    struct Writes(HashMap<Base, Vec<(u64, u64)>>);
    impl Writes {
        /// Whether these are the writes that construct an FUObjectHashTables at `place`.
        fn are_tables(&self, (base, start): Place) -> bool {
            self.0.get(&base).is_some_and(|writes| {
                let bytes = written_bytes(writes);
                are_tables(&bytes, start)
            })
        }
    }

    fn written_bytes(writes: &[(u64, u64)]) -> HashSet<u64> {
        writes
            .iter()
            .flat_map(|(start, size)| (0..*size).map(|i| start.wrapping_add(i)))
            .collect()
    }

    /// Whether constructing an FUObjectHashTables at `start` would write these bytes.
    fn are_tables(bytes: &HashSet<u64>, start: u64) -> bool {
        let written = |offset: u64, size: u64| {
            (offset..offset + size).all(|i| bytes.contains(&start.wrapping_add(i)))
        };
        // The critical section in front of the maps is only written by the system.
        if (0..0x28).any(|offset| written(offset, 1)) {
            return false;
        }
        let is_layout = |maps: [u64; 5], map_size: u64, clears_flags: bool| {
            // Elements, allocation flags and hash of a TMap.
            // The inline allocations between them stay uninitialized, except for the flags in 4.25 on Linux.
            let is_map = |offset: u64| {
                let flags = offset + map_size - 0x30;
                written(offset, map_size - 0x40)
                    && written(flags - 0x10, 0x10) == clears_flags
                    && written(flags, 0x18)
                    && !written(flags + 0x18, 0x8)
                    && written(flags + 0x20, 0xc)
            };
            let end = maps[4] + map_size;
            let is_last_two = |offset: u64| is_map(offset) && is_map(offset + map_size);
            // Newer versions have two more maps after one or two counters.
            // A map right after the fifth is only possible if a game added it in front of those.
            // Anything else is some other class.
            maps.into_iter().all(is_map)
                && (!is_map(end) || is_last_two(end + 0x58) || is_last_two(end + 0x60))
        };
        is_layout([0x28, 0x78, 0xc8, 0x118, 0x168], 0x50, false)
            || is_layout([0x28, 0x78, 0xc8, 0x118, 0x168], 0x50, true)
            // Three of the maps have a lock count outside of shipping builds.
            || is_layout([0x28, 0x80, 0xd0, 0x128, 0x180], 0x50, false)
            // Dead Island 2 has a name in front of the element count of each map.
            || is_layout([0x28, 0x80, 0xd8, 0x130, 0x188], 0x58, false)
    }

    /// Finds something that looks like the tables and is constructed by the code after `address`.
    /// Returns its offset from whatever register or address the code uses.
    /// This is a cheap check that does not follow branches.
    pub fn are_constructed_after(img: &Image<'_>, address: u64) -> Option<u64> {
        let bytes = img.memory.range_from(address..).ok()?;
        let mut info = InstructionInfoFactory::new();
        let mut registers = Registers::default();
        let mut writes = Writes::default();
        for inst in Decoder::with_ip(64, bytes, address, DecoderOptions::NONE)
            .iter()
            .take(200)
        {
            if inst.is_invalid()
                || !matches!(
                    inst.flow_control(),
                    FlowControl::Next
                        | FlowControl::Call
                        | FlowControl::IndirectCall
                        | FlowControl::ConditionalBranch
                )
            {
                break;
            }
            registers.step(&inst, &mut info, &mut writes);
        }
        // Each map takes several writes.
        writes
            .0
            .values()
            .filter(|w| w.len() > 20)
            .find_map(|writes| {
                let bytes = written_bytes(writes);
                writes
                    .iter()
                    .map(|(first_map, _)| first_map.wrapping_sub(0x28))
                    .find(|start| are_tables(&bytes, *start))
            })
    }

    struct Call {
        /// `None` for calls through a pointer
        target: Option<u64>,
        args: [Place; 2],
        /// Whether there is a branch before the call
        is_conditional: bool,
    }

    #[derive(Default)]
    struct Function {
        writes: Writes,
        calls: Vec<Call>,
        returns: Vec<Place>,
        /// Whether it reads the epoch that guards thread safe statics
        reads_tls: bool,
    }
    impl Function {
        /// Returns `None` if the function is too long or cannot be read.
        fn read(img: &Image<'_>, address: u64) -> Option<Self> {
            let mut function = Self::default();
            let mut info = InstructionInfoFactory::new();
            let mut registers = Registers::default();
            // Registers at the targets of branches
            let mut saved = HashMap::new();
            let mut next = 0;
            let mut count = 0;
            let mut is_conditional = false;
            // Dumped exes can be without function ranges.
            let has_range = matches!(img.get_root_function(address), Ok(Some(_)));
            let is_inside = |ip| {
                !has_range
                    || matches!(img.get_root_function(ip), Ok(Some(f)) if f.range.start == address)
            };

            disassemble(img, address, |inst| {
                let ip = inst.ip();
                if !is_inside(ip) {
                    next = 0;
                    return Ok(Control::Break);
                }
                count += 1;
                if count > MAX_INSTRUCTIONS {
                    return Ok(Control::Exit);
                }
                if ip != next {
                    registers = saved.get(&ip).cloned().unwrap_or_default();
                }
                next = inst.next_ip();
                function.reads_tls |=
                    inst.memory_segment() == Register::GS && inst.memory_displacement64() == 0x58;

                let mut call = |target| {
                    function.calls.push(Call {
                        target,
                        args: [Register::RCX, Register::RDX].map(|r| registers.get(r)),
                        is_conditional,
                    })
                };
                // A tail call returns something unknown.
                let unknown = (Some((Register::RAX, ip)), 0);
                match inst.flow_control() {
                    FlowControl::Call => call(Some(inst.near_branch_target())),
                    FlowControl::IndirectCall => call(None),
                    FlowControl::ConditionalBranch => {
                        is_conditional = true;
                        saved.insert(inst.near_branch_target(), registers.clone());
                    }
                    FlowControl::UnconditionalBranch => {
                        next = 0;
                        let target = inst.near_branch_target();
                        if !is_inside(target) {
                            call(Some(target));
                            function.returns.push(unknown);
                            return Ok(Control::Break);
                        }
                        saved.insert(target, registers.clone());
                    }
                    FlowControl::IndirectBranch => {
                        next = 0;
                        call(None);
                        function.returns.push(unknown);
                        return Ok(Control::Break);
                    }
                    FlowControl::Return => {
                        next = 0;
                        function.returns.push(registers.get(Register::RAX));
                    }
                    _ => {}
                }
                registers.step(inst, &mut info, &mut function.writes);
                Ok(Control::Continue)
            })
            .ok()?;

            (count <= MAX_INSTRUCTIONS).then_some(function)
        }

        /// The static that the function returns a reference to
        fn returned_static(&self) -> Option<Place> {
            let place = *self.returns.first()?;
            (place.0.is_none() && self.returns.iter().all(|r| *r == place)).then_some(place)
        }

        /// Places where the function constructs the tables, starting from the calls that match.
        fn constructs(&self, matches: impl Fn(&Call) -> bool) -> impl Iterator<Item = Place> {
            self.calls
                .iter()
                .filter(move |call| call.args[1] == SPIN_COUNT && matches(call))
                .map(|call| call.args[0])
                .filter(|place| self.writes.are_tables(*place))
        }
    }

    /// Whether the function always constructs the tables.
    pub fn is_constructor(img: &Image<'_>, address: u64) -> bool {
        Function::read(img, address)
            .is_some_and(|f| f.constructs(|call| !call.is_conditional).next().is_some())
    }

    /// Whether the function returns static tables and constructs them on the first call.
    pub fn is_get(img: &Image<'_>, address: u64) -> bool {
        let Some(get) = Function::read(img, address) else {
            return false;
        };
        let Some(tables) = get.returned_static() else {
            return false;
        };

        get.constructs(|call| call.is_conditional)
            .any(|place| place == tables)
            || get
                .calls
                .iter()
                .any(|call| call.is_conditional && constructed_by(img, call) == Some(tables))
    }

    /// Place of the tables that the call constructs
    fn constructed_by(img: &Image<'_>, call: &Call) -> Option<Place> {
        let constructor = Function::read(img, call.target?)?;
        let place = constructor.constructs(|call| !call.is_conditional).next()?;
        Some(if place == THIS { call.args[0] } else { place })
    }

    /// Statics where the function constructs the tables, by itself or by calling a constructor.
    pub fn constructed_statics(
        img: &Image<'_>,
        address: u64,
        constructors: &BTreeSet<u64>,
    ) -> BTreeSet<u64> {
        let Some(function) = Function::read(img, address) else {
            return BTreeSet::new();
        };
        let is_constructor = |call: &&Call| call.target.is_some_and(|f| constructors.contains(&f));
        let called = function
            .calls
            .iter()
            .filter(is_constructor)
            .filter_map(|call| constructed_by(img, call));
        function
            .constructs(|_| true)
            .chain(called)
            .filter_map(|(base, address)| base.is_none().then_some(address))
            .collect()
    }

    /// Protected exes keep a jump at the original address.
    fn follow_jump(img: &Image<'_>, address: u64) -> u64 {
        match disassemble_single(img, address) {
            Ok(Some(inst)) if inst.flow_control() == FlowControl::UnconditionalBranch => {
                inst.near_branch_target()
            }
            _ => address,
        }
    }

    /// The static that a getter returns
    pub fn returned_static(img: &Image<'_>, address: u64) -> Option<u64> {
        let get = Function::read(img, follow_jump(img, address))?;
        get.returned_static().map(|(_, address)| address)
    }

    /// Whether the function returns a thread safe static that is more than a critical section.
    pub fn is_static_getter(img: &Image<'_>, address: u64) -> bool {
        let Some(get) = Function::read(img, follow_jump(img, address)) else {
            return false;
        };
        let Some(place) = get.returned_static() else {
            return false;
        };
        let is_critical_section = get
            .calls
            .iter()
            .any(|call| call.target.is_none() && call.args[0] == place);
        let has_members = get.writes.0.get(&None).is_some_and(|writes| {
            writes
                .iter()
                .any(|(address, _)| (0x28..0x400).contains(&address.wrapping_sub(place.1)))
        });
        get.reads_tls && (!is_critical_section || has_members)
    }

    /// Whether at least a third of the calls are followed by a lock of the returned object.
    /// The lock is a critical section at the start of the object.
    pub fn are_results_locked(img: &Image<'_>, calls: &[u64]) -> bool {
        let is_locked = |call: u64| {
            let Ok(bytes) = img.memory.range_from(call..) else {
                return false;
            };
            let result = (Some((Register::RAX, call)), 0);
            let mut info = InstructionInfoFactory::new();
            let mut registers = Registers::default();
            for inst in Decoder::with_ip(64, bytes, call, DecoderOptions::NONE)
                .iter()
                .take(60)
            {
                match inst.flow_control() {
                    FlowControl::IndirectCall if registers.get(Register::RCX) == result => {
                        return true;
                    }
                    FlowControl::Return | FlowControl::Interrupt | FlowControl::Exception => break,
                    _ => registers.step(&inst, &mut info, &mut Writes::default()),
                }
            }
            false
        };
        let locked = calls.iter().filter(|call| is_locked(**call)).count();
        locked > 0 && locked * 3 >= calls.len()
    }
}
