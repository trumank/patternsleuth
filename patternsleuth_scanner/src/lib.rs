use anyhow::{Context, Error, Result, bail};

#[derive(Clone, Eq, PartialEq)]
pub struct PatternSimple {
    pub sig: Vec<u8>,
    pub mask: Vec<u8>,
}
impl PatternSimple {
    #[inline(always)]
    pub fn is_match(&self, data: &[u8], index: usize) -> bool {
        for i in 0..self.len() {
            if data[index + i] & self.mask[i] != self.sig[i] {
                return false;
            }
        }
        true
    }
    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> usize {
        self.sig.len()
    }
    pub fn iter(&self) -> std::iter::Zip<std::slice::Iter<'_, u8>, std::slice::Iter<'_, u8>> {
        self.sig.iter().zip(&self.mask)
    }
    /// Signature and mask of the two bytes at `offset`
    fn pair(&self, offset: usize) -> (u16, u16) {
        let pair = |v: &[u8]| u16::from_le_bytes([v[offset], *v.get(offset + 1).unwrap_or(&0)]);
        (pair(&self.sig), pair(&self.mask))
    }
    /// Every pair of bytes that can be at `offset`
    fn pairs(&self, offset: usize) -> impl Iterator<Item = u16> {
        let (sig, mask) = self.pair(offset);
        let mut free = Some(0u16);
        std::iter::from_fn(move || {
            let bits = free?;
            // counts up in the bits that are not in the mask
            free = Some((bits | mask).wrapping_add(1) & !mask).filter(|b| *b != 0);
            Some(sig | bits)
        })
    }
}

fn fmt_byte(f: &mut std::fmt::Formatter<'_>, sig: u8, mask: u8) -> std::fmt::Result {
    if mask == 0 {
        write!(f, "??")?;
    } else if mask == 0xff {
        write!(f, "{sig:02X}")?;
    } else if mask == 0x0f {
        write!(f, "?{:X}", sig & 0xf)?;
    } else if mask == 0xf0 {
        write!(f, "{:X}?", sig >> 4)?;
    } else {
        for bit in (0..8).rev() {
            if mask >> bit & 1 == 1 {
                write!(f, "{}", sig >> bit & 1)?;
            } else {
                write!(f, "?")?;
            }
        }
    }
    Ok(())
}

impl Display for PatternSimple {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:02X}", self.sig[0])?;
        for (sig, mask) in self.iter().skip(1) {
            write!(f, " ")?;
            fmt_byte(f, *sig, *mask)?;
        }
        Ok(())
    }
}
impl std::fmt::Debug for PatternSimple {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "PatternSimple(\"{self}\")")
    }
}

#[derive(Clone, Eq, PartialEq)]
pub struct Pattern {
    pub simple: PatternSimple,
    pub custom_offset: usize,
    pub captures: Vec<std::ops::Range<usize>>,
    pub xrefs: Vec<(usize, Xref)>,
}

#[derive(Debug, Eq, PartialEq)]
pub struct Capture<'data> {
    pub address: usize,
    pub data: &'data [u8],
}

impl TryFrom<String> for Pattern {
    type Error = Error;
    fn try_from(string: String) -> Result<Self, <Self as TryFrom<String>>::Error> {
        Self::new(string)
    }
}
impl TryFrom<&str> for Pattern {
    type Error = Error;
    fn try_from(string: &str) -> Result<Self, <Self as TryFrom<&str>>::Error> {
        Self::new(string)
    }
}

impl Pattern {
    fn parse_binary_patern(s: &str) -> Option<(u8, u8)> {
        if s.len() == 8 {
            let mut sig = 0;
            let mut mask = 0;
            for (i, b) in s.chars().enumerate() {
                let i = 7 - i;
                match b {
                    '0' => {
                        mask |= 1 << i;
                    }
                    '1' => {
                        sig |= 1 << i;
                        mask |= 1 << i;
                    }
                    '?' => {}
                    _ => return None,
                }
            }
            Some((sig, mask))
        } else {
            None
        }
    }

    fn parse_hex_pattern(s: &str) -> Option<(u8, u8)> {
        if s.len() == 2 {
            let mut sig = 0;
            let mut mask = 0;
            for (i, b) in s.chars().enumerate() {
                let i = (1 - i) * 4;
                if let Some(digit) = b.to_digit(16) {
                    sig |= (digit as u8) << i;
                    mask |= 0xf << i;
                } else if b != '?' {
                    return None;
                }
            }
            Some((sig, mask))
        } else {
            None
        }
    }

    fn parse_maybe_hex(s: &str) -> Result<usize> {
        Ok(s.strip_prefix("0x")
            .map(|s| usize::from_str_radix(s, 16))
            .unwrap_or_else(|| s.parse())?)
    }

    fn parse_maybe_hex_u32(s: &str) -> Result<u32> {
        Ok(s.strip_prefix("0x")
            .map(|s| u32::from_str_radix(s, 16))
            .unwrap_or_else(|| s.parse())?)
    }

    pub fn new<S: AsRef<str>>(s: S) -> Result<Self> {
        let mut sig = vec![];
        let mut mask = vec![];
        let mut custom_offset = 0;

        let mut capture_stack = vec![];
        let mut captures = vec![];
        let mut xrefs = vec![];

        let mut i = 0;
        for w in s.as_ref().split_whitespace() {
            if let Some((s, m)) =
                Self::parse_hex_pattern(w).or_else(|| Self::parse_binary_patern(w))
            {
                sig.push(s);
                mask.push(m);
                i += 1;
            } else {
                match w {
                    "|" => {
                        custom_offset = i;
                    }
                    "[" => {
                        capture_stack.push(i);
                    }
                    "]" => {
                        if let Some(start) = capture_stack.pop() {
                            captures.push(start..i);
                        } else {
                            bail!("unexpected closing capture at word {i}");
                        }
                    }
                    _ => {
                        if let Some(xref) = w.strip_prefix('X').map(Self::parse_maybe_hex) {
                            let xref =
                                Xref(xref.with_context(|| format!("failed to parse xref {w}"))?);
                            xrefs.push((sig.len(), xref));
                            for _ in 0..4 {
                                sig.push(0);
                                mask.push(0);
                            }
                            i += 4;
                        } else if w.starts_with("0x") {
                            sig.extend(u32::to_le_bytes(
                                Self::parse_maybe_hex_u32(w)
                                    .with_context(|| format!("failed to parse 4-bytes hex {w}"))?,
                            ));
                            mask.extend([0xff; 4]);
                            i += 4;
                        } else {
                            bail!("bad pattern word \"{}\"", w)
                        }
                    }
                }
            }
        }
        if let Some(start) = capture_stack.pop() {
            bail!("unclosed capture at word {start}");
        }
        if sig.is_empty() {
            bail!("pattern must match at least one byte");
        }

        Ok(Self {
            simple: PatternSimple { sig, mask },
            custom_offset,
            captures,
            xrefs,
        })
    }
    /// Create a pattern from a literal `Vec<u8>` with `mask` filled with 0xff and `custom_offset = 0`.
    pub fn from_bytes(sig: Vec<u8>) -> Result<Self> {
        Ok(Self {
            simple: PatternSimple {
                mask: vec![0xff; sig.len()],
                sig,
            },
            custom_offset: 0,
            captures: vec![],
            xrefs: vec![],
        })
    }
    #[inline(always)]
    pub fn is_match(&self, data: &[u8], base_address: usize, index: usize) -> bool {
        self.simple.is_match(data, index)
            && self.xrefs.iter().all(|(offset, xref)| {
                (base_address + index + offset + 4)
                    .checked_add_signed(i32::from_le_bytes(
                        data[index + offset..index + offset + 4].try_into().unwrap(),
                    ) as isize)
                    .map(|x| x == xref.0)
                    .unwrap_or(false)
            })
    }
    pub fn captures<'data>(
        &self,
        data: &'data [u8],
        base_address: usize,
        index: usize,
    ) -> Option<Vec<Capture<'data>>> {
        self.is_match(data, base_address, index).then(|| {
            self.captures
                .iter()
                .map(|c| Capture {
                    address: base_address + index + c.start,
                    data: &data[c.start + index..c.end + index],
                })
                .collect()
        })
    }
    /// compute virtual address from address relative to section as well as account for
    /// custom_offset
    pub fn compute_result(&self, _data: &[u8], base_address: usize, index: usize) -> usize {
        base_address + index + self.custom_offset
    }
}

impl Display for Pattern {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:02X}", self.simple.sig[0])?;
        let mut iter = self.simple.iter().enumerate().skip(1);
        while let Some((i, (sig, mask))) = iter.next() {
            if i == self.custom_offset {
                write!(f, " |")?;
            }
            write!(f, " ")?;
            if *mask == 0
                && let Some((_offset, xref)) =
                    self.xrefs.iter().find(|(offset, _xref)| *offset == i)
            {
                write!(f, "X0x{:X}", xref.0)?;
                iter.nth(2); // skip 3
                continue;
            }
            fmt_byte(f, *sig, *mask)?;
        }
        Ok(())
    }
}
impl std::fmt::Debug for Pattern {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Pattern(\"{self}\")")
    }
}

#[derive(Debug, Clone, Copy, Hash, Eq, Ord, PartialEq, PartialOrd)]
pub struct Xref(pub usize);

use std::{collections::BTreeMap, fmt::Display};

/// Place in a pattern where the scan looks for it
#[derive(Clone, Copy)]
struct Anchor<'p> {
    pattern_index: usize,
    pattern: &'p Pattern,
    offset: usize,
}
impl Anchor<'_> {
    #[inline(always)]
    fn add_match(
        &self,
        data: &[u8],
        base_address: usize,
        index: usize,
        matches: &mut Vec<(usize, usize)>,
    ) {
        if let Some(start) = index.checked_sub(self.offset)
            && self.pattern.is_match(data, base_address, start)
        {
            matches.push((
                self.pattern_index,
                self.pattern.compute_result(data, base_address, start),
            ));
        }
    }
}

/// Patterns that have an xref at the same place, by the address it refers to
struct XrefGroup<'p> {
    anchor_offset: usize,
    xref_offset: usize,
    targets: BTreeMap<usize, Vec<Anchor<'p>>>,
}

/// Patterns that accept the same two bytes at their anchor
#[derive(Default)]
struct Bucket<'p> {
    anchors: Vec<Anchor<'p>>,
    xref_groups: Vec<XrefGroup<'p>>,
}
impl<'p> Bucket<'p> {
    fn insert(&mut self, anchor: Anchor<'p>) {
        let Some((xref_offset, xref)) = anchor.pattern.xrefs.first() else {
            self.anchors.push(anchor);
            return;
        };
        let group = self
            .xref_groups
            .iter()
            .position(|g| g.anchor_offset == anchor.offset && g.xref_offset == *xref_offset)
            .unwrap_or_else(|| {
                self.xref_groups.push(XrefGroup {
                    anchor_offset: anchor.offset,
                    xref_offset: *xref_offset,
                    targets: Default::default(),
                });
                self.xref_groups.len() - 1
            });
        self.xref_groups[group]
            .targets
            .entry(xref.0)
            .or_default()
            .push(anchor);
    }
    #[inline(always)]
    fn add_matches(
        &self,
        data: &[u8],
        base_address: usize,
        index: usize,
        matches: &mut Vec<(usize, usize)>,
    ) {
        for anchor in &self.anchors {
            anchor.add_match(data, base_address, index, matches);
        }
        for group in &self.xref_groups {
            let Some(start) = index.checked_sub(group.anchor_offset) else {
                continue;
            };
            let xref = start + group.xref_offset;
            let target = (base_address + xref + 4).checked_add_signed(i32::from_le_bytes(
                data[xref..xref + 4].try_into().unwrap(),
            ) as isize);
            for anchor in target
                .and_then(|t| group.targets.get(&t))
                .into_iter()
                .flatten()
            {
                anchor.add_match(data, base_address, index, matches);
            }
        }
    }
}

/// Finds the patterns that can match at any two bytes
struct PairTable<'p> {
    /// Index into `buckets` for each pair, where 0 is an empty bucket
    bucket_indexes: Vec<u32>,
    buckets: Vec<Bucket<'p>>,
    anchors: Vec<Anchor<'p>>,
}
impl<'p> PairTable<'p> {
    fn new(patterns: &[&'p Pattern], data: &[u8]) -> Self {
        let pair_counts = count_pairs(data);
        let mut table = Self {
            bucket_indexes: vec![0; 1 << 16],
            buckets: vec![Default::default()],
            anchors: vec![],
        };
        for (pattern_index, pattern) in patterns.iter().enumerate() {
            let anchor = Anchor {
                pattern_index,
                pattern,
                offset: rarest_offset(&pattern.simple, &pair_counts),
            };
            for pair in pattern.simple.pairs(anchor.offset) {
                let index = &mut table.bucket_indexes[pair as usize];
                if *index == 0 {
                    *index = table.buckets.len() as u32;
                    table.buckets.push(Default::default());
                }
                table.buckets[*index as usize].insert(anchor);
            }
            table.anchors.push(anchor);
        }
        table
    }
    /// Every byte that a pair with patterns can start with
    fn first_bytes(&self) -> Vec<u8> {
        (0..=u8::MAX)
            .filter(|first| {
                let pairs = self.bucket_indexes.iter().skip(*first as usize);
                pairs.step_by(1 << 8).any(|index| *index != 0)
            })
            .collect()
    }
    #[inline(always)]
    fn bucket(&self, pair: [u8; 2]) -> Option<&Bucket<'p>> {
        let index = self.bucket_indexes[u16::from_le_bytes(pair) as usize];
        (index != 0).then(|| &self.buckets[index as usize])
    }
}

/// Counts how often each pair of bytes occurs in a sample of the data.
fn count_pairs(data: &[u8]) -> Vec<u32> {
    const BLOCKS: usize = 256;
    const BLOCK_SIZE: usize = 4096;

    let mut counts = vec![0; 1 << 16];
    for block in data.chunks((data.len() / BLOCKS).max(BLOCK_SIZE)) {
        for pair in block[..block.len().min(BLOCK_SIZE)].windows(2) {
            counts[u16::from_le_bytes([pair[0], pair[1]]) as usize] += 1;
        }
    }
    counts
}

/// Offset of the two bytes in the pattern that occur the least in the data
fn rarest_offset(pattern: &PatternSimple, pair_counts: &[u32]) -> usize {
    let rarest = |known_bits: u32| {
        (0..pattern.len())
            .filter(|i| pattern.pair(*i).1.count_ones() >= known_bits)
            .min_by_key(|i| -> u64 {
                let pairs = pattern.pairs(*i);
                pairs.map(|p| pair_counts[p as usize] as u64).sum()
            })
    };
    rarest(16).or_else(|| rarest(8)).unwrap_or(0)
}

pub fn scan_pattern(patterns: &[&Pattern], base_address: usize, data: &[u8]) -> Vec<Vec<usize>> {
    use rayon::prelude::*;

    const CHUNK_SIZE: usize = 1 << 20;

    let mut result_bins = patterns.iter().map(|_| vec![]).collect::<Vec<_>>();

    if patterns.is_empty() {
        return result_bins;
    }

    let table = PairTable::new(patterns, data);
    let first_bytes = table.first_bytes();

    let max = patterns.iter().map(|p| p.simple.len()).max().unwrap();

    // cut middle short such that even the longest pattern doesn't have to bounds check
    let middle = data.len().saturating_sub(max);

    // middle
    let mut matches: Vec<_> = (0..middle.div_ceil(CHUNK_SIZE))
        .into_par_iter()
        .map(|chunk| {
            let mut matches = vec![];
            let start = chunk * CHUNK_SIZE;
            let end = (start + CHUNK_SIZE).min(middle);
            let chunk = &data[start..end];

            let mut check = |i, pair| {
                if let Some(bucket) = table.bucket(pair) {
                    bucket.add_matches(data, base_address, start + i, &mut matches);
                }
            };
            let check_at = |i| check(i, [data[start + i], data[start + i + 1]]);
            match first_bytes[..] {
                // searching for a few bytes is faster than looking up every pair
                [a] => memchr::memchr_iter(a, chunk).for_each(check_at),
                [a, b] => memchr::memchr2_iter(a, b, chunk).for_each(check_at),
                [a, b, c] => memchr::memchr3_iter(a, b, c, chunk).for_each(check_at),
                _ => {
                    for (i, pair) in data[start..=end].windows(2).enumerate() {
                        check(i, [pair[0], pair[1]]);
                    }
                }
            }
            matches
        })
        .flatten()
        .collect();

    // suffix
    for anchor in &table.anchors {
        let end = (data.len() + 1).saturating_sub(anchor.pattern.simple.len());
        for start in middle.saturating_sub(anchor.offset)..end {
            anchor.add_match(data, base_address, start + anchor.offset, &mut matches);
        }
    }

    for (pi, addr) in matches {
        result_bins[pi].push(addr);
    }

    result_bins
}

pub fn scan_xref(patterns: &[&Xref], base_address: usize, data: &[u8]) -> Vec<Vec<usize>> {
    use rayon::prelude::*;

    let mut bins = patterns.iter().map(|_| vec![]).collect::<Vec<_>>();

    if patterns.is_empty() {
        return bins;
    }

    let mut patterns = patterns.to_vec();
    patterns.sort();

    let mut matches = vec![];

    let width = 4;

    let first_byte_data = &data[0..data.len().saturating_sub(width - 1)];
    let chunk_size = (first_byte_data.len()
        / std::thread::available_parallelism().unwrap_or(std::num::NonZeroUsize::new(1).unwrap()))
    .max(1);

    let chunks: Vec<_> = first_byte_data.chunks(chunk_size).enumerate().collect();
    matches.append(
        &mut chunks
            .par_iter()
            .map(|(chunk_index, chunk)| {
                let mut matches = vec![];
                let offset = chunk_index * chunk_size;

                for j in offset..offset + chunk.len() {
                    if let Some(address) = (base_address + width + j).checked_add_signed(
                        i32::from_le_bytes(data[j..j + width].try_into().unwrap())
                            .try_into()
                            .unwrap(),
                    ) && let Ok(i) = patterns.binary_search_by_key(&address, |p| p.0)
                    {
                        // match found
                        let addr = base_address + j;
                        {
                            // walk backwards until unequal
                            let mut i = i;
                            while let Some(prev) = (i > 0).then(|| patterns.get(i - 1)).flatten() {
                                if prev.0 != address {
                                    break;
                                }
                                matches.push((i - 1, addr));
                                i -= 1;
                            }
                        }
                        {
                            // walk forwards until unequal
                            let mut i = i;
                            while let Some(next) = patterns.get(i) {
                                if next.0 != address {
                                    break;
                                }
                                matches.push((i, addr));
                                i += 1;
                            }
                        }
                    }
                }
                matches
            })
            .flatten()
            .collect::<Vec<_>>(),
    );

    for (pi, addr) in matches {
        bins[pi].push(addr);
    }

    bins
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn test_parse_bits() {
        assert_eq!(None, Pattern::parse_binary_patern("0000000"));
        assert_eq!(None, Pattern::parse_binary_patern("000000000"));
        assert_eq!(Some((0, 0xff)), Pattern::parse_binary_patern("00000000"));
        assert_eq!(
            Some((0b0000_0000, 0b0111_1111)),
            Pattern::parse_binary_patern("?0000000")
        );
        assert_eq!(
            Some((0b0100_0000, 0b0111_1111)),
            Pattern::parse_binary_patern("?1000000")
        );
    }

    #[test]
    fn test_parse_hex() {
        assert_eq!(Some((0xff, 0xff)), Pattern::parse_hex_pattern("ff"));
        assert_eq!(Some((0x00, 0xff)), Pattern::parse_hex_pattern("00"));
        assert_eq!(Some((0x0f, 0x0f)), Pattern::parse_hex_pattern("?f"));
        assert_eq!(Some((0x00, 0x0f)), Pattern::parse_hex_pattern("?0"));
        assert_eq!(Some((0x00, 0xf0)), Pattern::parse_hex_pattern("0?"));
        assert_eq!(None, Pattern::parse_hex_pattern("z0"));
        assert_eq!(None, Pattern::parse_hex_pattern("0"));
        assert_eq!(None, Pattern::parse_hex_pattern("000"));
    }

    #[test]
    fn test_build_pattern() {
        assert!(Pattern::new("?? ??").is_ok());
        assert_eq!(
            Pattern {
                simple: PatternSimple {
                    sig: vec![0, 0],
                    mask: vec![0xff, 0],
                },
                custom_offset: 0,
                captures: vec![],
                xrefs: vec![],
            },
            Pattern::new("00 ??").unwrap()
        );
        assert_eq!(
            Pattern {
                simple: PatternSimple {
                    sig: vec![0x10, 0],
                    mask: vec![0xff, 0],
                },
                custom_offset: 0,
                captures: vec![],
                xrefs: vec![],
            },
            Pattern::new("10 ??").unwrap()
        );
        assert_eq!(
            Pattern {
                simple: PatternSimple {
                    sig: vec![0x10, 0, 0b01010011],
                    mask: vec![0xff, 0, 0b11011011],
                },
                custom_offset: 0,
                captures: vec![],
                xrefs: vec![],
            },
            Pattern::new("10 ?? 01?10?11").unwrap()
        );
    }

    #[test]
    fn test_display_pattern() {
        assert_eq!(
            Pattern::new("12 34 | 56").unwrap().to_string(),
            "12 34 | 56"
        );
        assert_eq!(
            Pattern::new("12 34 | 56").unwrap().simple.to_string(),
            "12 34 56"
        );

        assert_eq!(Pattern::new("12 34 56").unwrap().to_string(), "12 34 56");
        assert_eq!(
            Pattern::new("12 34 56").unwrap().simple.to_string(),
            "12 34 56"
        );

        assert_eq!(
            Pattern::new("12 X0x34 56").unwrap().to_string(),
            "12 X0x34 56"
        );
        assert_eq!(
            Pattern::new("12 X0x34 56").unwrap().simple.to_string(),
            "12 ?? ?? ?? ?? 56"
        );

        assert_eq!(
            Pattern::new("12 ?3 45").unwrap().simple.to_string(),
            "12 ?3 45"
        );
        assert_eq!(
            Pattern::new("12 3? 45").unwrap().simple.to_string(),
            "12 3? 45"
        );
        assert_eq!(
            Pattern::new("12 ?0000001 45").unwrap().simple.to_string(),
            "12 ?0000001 45"
        );
        assert_eq!(
            Pattern::new("12 ??100??1 45").unwrap().simple.to_string(),
            "12 ??100??1 45"
        );
    }

    #[test]
    fn test_captures() {
        assert!(Pattern::new("?? [ ??").is_err());
        assert!(Pattern::new("?? ] ??").is_err());
        assert!(Pattern::new("[ ] ?? ] ??").is_err());
        assert_eq!(
            Pattern {
                simple: PatternSimple {
                    sig: vec![0, 0, 0x10, 0x20],
                    mask: vec![0xff, 0, 0xff, 0xff],
                },
                custom_offset: 0,
                captures: vec![2..2, 1..2, 2..4],
                xrefs: vec![],
            },
            Pattern::new("00 [ ?? [ ] ] [ 10 20 ]").unwrap()
        );

        assert_eq!(
            Some(vec![Capture {
                address: 100 + 3,
                data: &[0x99]
            }]),
            Pattern::new("10 20 30 [ ?? ]")
                .unwrap()
                .captures(b"\x10\x20\x30\x99", 100, 0)
        );

        assert_eq!(
            Some(vec![Capture {
                address: 100 + 2,
                data: &[0x30]
            }]),
            Pattern::new("20 [ ?? ]")
                .unwrap()
                .captures(b"\x10\x20\x30\x99\x24", 100, 1)
        );
    }

    type PatternScanFn =
        fn(patterns: &[&Pattern], base_address: usize, data: &[u8]) -> Vec<Vec<usize>>;

    type XrefScanFn = fn(patterns: &[&Xref], base_address: usize, data: &[u8]) -> Vec<Vec<usize>>;

    #[test]
    fn test_scan_pattern() {
        test_scan_algo(scan_pattern);
    }

    fn test_scan_algo(scan: PatternScanFn) {
        let patterns = [&Pattern::new("01").unwrap()];

        let len = 64;
        let lanes = 32;
        let base = 123;

        let data = vec![1; len + lanes];
        let matches: Vec<_> = (base..len + base).collect();

        for i in 0..lanes {
            let slice = &data[i..i + len];
            assert_eq!(vec![matches.clone()], scan(&patterns, base, slice));
        }

        let patterns = [&Pattern::new("01 02").unwrap()];

        // obtuse generator to test every combination of chunk boundaries
        let data: Vec<_> = std::iter::repeat_n([1, 2, 3], 32).flatten().collect();
        let matches: Vec<_> = (0..3)
            .map(|offset| {
                (0..len / 3)
                    .map(|i| i * 3 + offset + base)
                    .collect::<Vec<_>>()
            })
            .collect();

        for i in 0..(len - lanes) {
            let slice = &data[i..i + len];
            let res = scan(&patterns, base, slice);
            assert_eq!(vec![matches[(3 - (i % 3)) % 3].clone()], res);
        }
    }

    #[test]
    fn test_scan_xref() {
        test_scan_xref_algo(scan_xref);
    }

    fn test_scan_xref_algo(scan: XrefScanFn) {
        let scans = [
            &Xref(0x504030a),
            &Xref(0x504030a),
            &Xref(0x504030a),
            &Xref(0x504030a),
        ];

        let mut res = scan(&scans, 3, &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10]);
        res.sort();
        assert_eq!(vec![vec![4], vec![4], vec![4], vec![4]], res);
    }
}
