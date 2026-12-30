//! Shared subset planning and format-specific table assembly.

use super::{
    charstring::{
        self, operand_stack, CharStringActions, Flattener, Interpreter, Program, Recorder, Sharing,
        Value,
    },
    dict::{self, Entry},
    encoding, make_op_esc,
    source::{Cff1, CffFlavor, Source},
    Error, Result, OP_CALLGSUBR, OP_CALLSUBR, OP_ENDCHAR, OP_FD_ARRAY, OP_PRIVATE, OP_SUBRS,
};
use crate::{FastHashMap, Plan, SubsetFlags, MAX_SUBSET_TABLE_SIZE_MIN};
use read_fonts::{
    collections::IntSet,
    limits::{MAX_OPS_MAX, MAX_OPS_MIN},
    ps::{cff::index::Index, PredefinedEncoding},
    types::GlyphId,
};
use std::collections::BTreeMap;

// DICT operators used only in `subset.rs` (`u16` to match `encoding::op` and
// HarfBuzz's `hb-cff-interp-common.hh`).
const OP_VERSION: u16 = 0;
const OP_NOTICE: u16 = 1;
const OP_FULL_NAME: u16 = 2;
const OP_FAMILY_NAME: u16 = 3;
const OP_WEIGHT: u16 = 4;
const OP_CHARSET: u16 = 15;
const OP_ENCODING: u16 = 16;
const OP_CHARSTRINGS: u16 = 17;
const OP_VSTORE: u16 = 24;
const OP_COPYRIGHT: u16 = make_op_esc(0);
const OP_POST_SCRIPT: u16 = make_op_esc(21);
const OP_BASE_FONT_NAME: u16 = make_op_esc(22);
const OP_ROS: u16 = make_op_esc(30);
const OP_FD_SELECT: u16 = make_op_esc(37);
const OP_FONT_NAME: u16 = make_op_esc(38);

fn gid_list(plan: &Plan) -> Vec<usize> {
    (0..plan.num_output_glyphs)
        .map(|i| {
            plan.reverse_glyph_map
                .get(&GlyphId::new(i as u32))
                .map_or(i, |g| g.to_u32() as usize)
        })
        .collect()
}

fn index_contains(index: &Index<'_>, byte: u8) -> bool {
    let count = index.count() as usize;
    if count == 0 {
        return false;
    }
    let data = match index {
        Index::Empty => unreachable!("a nonempty INDEX has a concrete format"),
        Index::Format1(index) => index.data(),
        Index::Format2(index) => index.data(),
    };
    // Stay within the INDEX when its last offset is valid. Otherwise scan all
    // available data so malformed offsets cannot hide valid subroutines.
    // HarfBuzz's sanitizer rejects this malformed INDEX instead.
    index
        .get_offset(count)
        .and_then(|end| data.get(..end))
        .unwrap_or(data)
        .contains(&byte)
}

pub(super) fn closure(source: &Source, glyphs: &mut IntSet<GlyphId>) -> Result<()> {
    // seac is invalid in CID-keyed fonts, matching HarfBuzz:
    // https://github.com/harfbuzz/harfbuzz/commit/e8f8ee612f30bb3724f1dd3522db09c270ec012d
    if source.cid || source.font.version() == 2 {
        return Ok(());
    }
    let charset = source.font.charset().ok_or(Error)?;
    // Match HarfBuzz's conservative shortcut: a call can only be skipped
    // when no source subroutine contains an `endchar` byte. Subroutinizers
    // commonly move endchar, so the shortcut is intentionally font-dependent.
    let subrs_may_end_in_seac = index_contains(source.font.global_subrs(), OP_ENDCHAR as u8)
        || source
            .fds
            .iter()
            .any(|fd| index_contains(&fd.subrs, OP_ENDCHAR as u8));
    let mut components = Vec::new();
    let mut stack = operand_stack::<Cff1>();
    // Range-based charsets require a linear scan per random lookup. Decode the
    // StandardEncoding SIDs (all <= 255) once on the first seac glyph so closure
    // stays linear in the glyph count and ignores trailing range bytes.
    // GID 0 (NOTDEF) marks an unresolved entry, matching HarfBuzz.
    let mut sid_to_gid: Option<[GlyphId; 256]> = None;
    let mut bytes_left = source.font.data().len();
    let mut ops_left = charstring::max_ops(source.font.data().len());
    for gid in glyphs.iter() {
        let Ok(fd) = source.fd(gid) else { continue };
        let Some(data) = source.font.charstrings().get(gid.to_u32() as usize) else {
            continue;
        };
        bytes_left = bytes_left.checked_sub(data.len()).ok_or(Error)?;
        if !super::charstring_may_end_in_seac(data, subrs_may_end_in_seac) {
            continue;
        }
        let mut rec = ();
        let mut interp =
            Interpreter::<Cff1, _, _>::new(source, &mut rec, fd, false, &mut stack, &mut ops_left);
        if interp.run(Program::Glyph(gid.to_u32()), data).is_err() {
            if ops_left == 0 {
                return Err(Error);
            }
            continue;
        }
        let Some((base, accent)) = interp.seac else {
            continue;
        };
        let sid_to_gid = sid_to_gid.get_or_insert_with(|| {
            let mut map = [GlyphId::NOTDEF; 256];
            for (gid, sid) in charset.iter() {
                let sid = usize::from(sid.to_u16());
                if sid != 0 {
                    if let Some(slot) = map.get_mut(sid) {
                        if *slot == GlyphId::NOTDEF {
                            *slot = gid;
                        }
                    }
                }
            }
            map
        });
        let resolved = [base, accent].map(|code| {
            PredefinedEncoding::Standard
                .sid(code)
                .and_then(|sid| sid_to_gid.get(usize::from(sid.to_u16())).copied())
                // HarfBuzz uses GID 0 to mean an unresolved component.
                .filter(|gid| gid.to_u32() != 0)
        });
        let [Some(base), Some(accent)] = resolved else {
            continue;
        };
        components.extend([base, accent]);
    }
    glyphs.extend(components);
    Ok(())
}

/// Limits the bytes of the charstrings, subroutines, strings and Private DICTs
/// that the subset of a CFF or CFF2 table may materialize.
///
/// INDEX offsets may share or overlap object bytes, and Font DICTs may share
/// Private DICTs or subroutines, so the materialized subset is not bounded by
/// the source table size. Matches HarfBuzz's `_hb_subset_table_try` output cap
/// (`HB_SUBSET_MAX_TABLE_SIZE_FACTOR` / `HB_SUBSET_MAX_TABLE_SIZE_MIN`).
pub(super) struct Budget(usize);

const MAX_SUBSET_TABLE_SIZE_FACTOR: usize = 256;

impl Budget {
    /// A budget for the subset of a CFF or CFF2 table, given the whole table.
    pub fn new(table_data: &[u8]) -> Self {
        Self(
            table_data
                .len()
                .saturating_mul(MAX_SUBSET_TABLE_SIZE_FACTOR)
                .clamp(MAX_SUBSET_TABLE_SIZE_MIN, i32::MAX as usize),
        )
    }

    fn remaining(&self) -> usize {
        self.0
    }

    /// Charges an object kept by the subset; returns an error once exhausted.
    fn charge(&mut self, object: &[u8]) -> Result<()> {
        // Charge at least one byte per object so empty objects in shared
        // INDEXes cannot accumulate unbounded Vec allocations and offsets.
        self.0 = self.0.checked_sub(object.len().max(1)).ok_or(Error)?;
        Ok(())
    }
}

pub(super) struct Programs {
    pub chars: Vec<Vec<u8>>,
    pub globals: Vec<Vec<u8>>,
    pub locals: Vec<Vec<Vec<u8>>>,
}

fn copy_index(index: &Index<'_>, budget: &mut Budget) -> Result<Vec<Vec<u8>>> {
    (0..index.count() as usize)
        .map(|i| {
            let object = index.get(i).ok_or(Error)?;
            budget.charge(object)?;
            Ok(object.to_vec())
        })
        .collect()
}

fn can_copy_identity_programs(source: &Source, plan: &Plan) -> bool {
    let flags = plan.subset_flags;
    plan.has_identity_glyph_map()
        && flags.contains(SubsetFlags::SUBSET_FLAGS_NOTDEF_OUTLINE)
        && !flags.contains(SubsetFlags::SUBSET_FLAGS_DESUBROUTINIZE)
        && !flags.contains(SubsetFlags::SUBSET_FLAGS_NO_HINTING)
        && source.font.charstrings().count() as usize == plan.num_output_glyphs
}

fn copy_identity_programs(source: &Source, budget: &mut Budget) -> Result<Programs> {
    Ok(Programs {
        chars: copy_index(source.font.charstrings(), budget)?,
        globals: copy_index(source.font.global_subrs(), budget)?,
        locals: source
            .fds
            .iter()
            .map(|fd| copy_index(&fd.subrs, budget))
            .collect::<Result<_>>()?,
    })
}

struct IdentityProgramCollector<'a, 's> {
    source: &'a Source<'s>,
    globals: IntSet<u32>,
    locals: Vec<IntSet<u32>>,
    copyable: bool,
}

impl<'s> IdentityProgramCollector<'_, 's> {
    fn source_program(&self, key: Program) -> Option<&'s [u8]> {
        match key {
            Program::Glyph(index) => self.source.font.charstrings().get(index as usize),
            Program::Local(fd, index) => {
                self.source.fds.get(fd as usize)?.subrs.get(index as usize)
            }
            Program::Global(_, index) => self.source.font.global_subrs().get(index as usize),
        }
    }
}

impl<'s> CharStringActions<'s> for IdentityProgramCollector<'_, 's> {
    const MATERIALIZE_BLENDS: bool = false;

    fn program(&mut self, key: Program, _data: &'s [u8]) {
        match key {
            Program::Global(_, index) => {
                self.globals.insert(index);
            }
            Program::Local(fd, index) => {
                if let Some(locals) = self.locals.get_mut(fd as usize) {
                    locals.insert(index);
                } else {
                    self.copyable = false;
                }
            }
            Program::Glyph(_) => {}
        }
    }

    fn call(
        &mut self,
        key: Program,
        start: usize,
        end: usize,
        target: Program,
        operand: &Value,
    ) -> Result<()> {
        let Some(origin) = operand.origin() else {
            self.copyable = false;
            return Ok(());
        };
        let (op, count, index) = match target {
            Program::Local(fd, index) => (
                OP_CALLSUBR as u8,
                self.source.fds.get(fd as usize).ok_or(Error)?.subrs.count() as usize,
                index,
            ),
            Program::Global(_, index) => (
                OP_CALLGSUBR as u8,
                self.source.font.global_subrs().count() as usize,
                index,
            ),
            Program::Glyph(_) => return Err(Error),
        };
        let (expected, expected_len) = encoding::integer_bytes(
            i32::try_from(index).map_err(|_| Error)? - encoding::bias(count),
        );
        let span = origin.span();
        self.copyable &= origin.program == key
            && span.end == start
            && self
                .source_program(key)
                .and_then(|data| data.get(span.start..end))
                .is_some_and(|bytes| {
                    bytes.len() == expected_len + 1
                        && bytes[..expected_len] == expected[..expected_len]
                        && bytes[expected_len] == op
                });
        Ok(())
    }
}

fn all_source_programs_reachable<F: CffFlavor>(
    source: &Source,
    plan: &Plan,
    ops_left: &mut usize,
) -> Result<bool> {
    let mut collector = IdentityProgramCollector {
        source,
        globals: IntSet::empty(),
        locals: vec![IntSet::empty(); source.fds.len()],
        copyable: true,
    };
    let mut stack = operand_stack::<F>();
    for &(_, old) in &plan.new_to_old_gid_list {
        let orig = old.to_u32();
        let data = source.font.charstrings().get(orig as usize).ok_or(Error)?;
        let fd = source.fd(old)?;
        let mut interpreter =
            Interpreter::<F, _, _>::new(source, &mut collector, fd, false, &mut stack, ops_left);
        interpreter.run(Program::Glyph(orig), data)?;
    }
    Ok(collector.copyable
        && collector.globals.len() == source.font.global_subrs().count() as u64
        && collector
            .locals
            .iter()
            .zip(&source.fds)
            .all(|(used, fd)| used.len() == fd.subrs.count() as u64))
}

fn remap_order(program: Program) -> (u8, u32, u32) {
    match program {
        Program::Glyph(index) => (0, index, 0),
        Program::Local(fd, index) => (1, fd, index),
        // HarfBuzz assigns global subroutine numbers in source order. The FD
        // is only internal context for globals whose local calls depend on it.
        Program::Global(fd, index) => (2, index, fd),
    }
}

pub(super) fn programs<F: CffFlavor>(
    source: &Source,
    plan: &Plan,
    budget: &mut Budget,
) -> Result<Programs> {
    let mut ops_left = charstring::max_ops(source.font.data().len());
    if can_copy_identity_programs(source, plan)
        && all_source_programs_reachable::<F>(source, plan, &mut ops_left)?
    {
        return copy_identity_programs(source, budget);
    }
    let desub = plan
        .subset_flags
        .contains(SubsetFlags::SUBSET_FLAGS_DESUBROUTINIZE);
    let nohint = plan
        .subset_flags
        .contains(SubsetFlags::SUBSET_FLAGS_NO_HINTING);
    // Most selected glyphs reach a small number of subroutines. Use a bounded
    // estimate and let the map grow rather than reserving for every source
    // subroutine in every FD. Desubroutinization does not use a recorder.
    const MAX_INITIAL_PROGRAM_CAPACITY: usize = 4096;
    let mut rec = (!desub).then(|| {
        Recorder::with_capacity(
            plan.new_to_old_gid_list
                .len()
                .saturating_mul(4)
                .min(MAX_INITIAL_PROGRAM_CAPACITY),
        )
    });
    let mut widths = FastHashMap::default();
    let mut roots = Vec::new();
    let mut chars = vec![F::empty_glyph(); plan.num_output_glyphs];
    let mut stack = operand_stack::<F>();
    let max_retained = source
        .font
        .data()
        .len()
        .saturating_mul(16)
        .clamp(MAX_OPS_MIN, MAX_OPS_MAX);
    for &(new, old) in &plan.new_to_old_gid_list {
        let gid = new.to_u32() as usize;
        let orig = old.to_u32();
        if gid == 0
            && !plan
                .subset_flags
                .contains(SubsetFlags::SUBSET_FLAGS_NOTDEF_OUTLINE)
        {
            if !F::CFF2 {
                let fd = source.fd(old)?;
                let data = source.font.charstrings().get(orig as usize).ok_or(Error)?;
                let mut actions = ();
                let mut interpreter = Interpreter::<F, _, _>::new(
                    source,
                    &mut actions,
                    fd,
                    nohint,
                    &mut stack,
                    &mut ops_left,
                );
                interpreter.run(Program::Glyph(orig), data)?;
                if let Some(width) = interpreter.width {
                    let mut empty = Vec::new();
                    encoding::encode(&mut empty, width, false)?;
                    empty.extend(F::empty_glyph());
                    chars[gid] = empty;
                }
            }
            continue;
        }
        let fd = source.fd(old)?;
        let data = source.font.charstrings().get(orig as usize).unwrap_or(&[]);
        let key = Program::Glyph(orig);
        if desub {
            chars[gid] = flatten_glyph::<F>(
                source,
                key,
                fd,
                data,
                nohint,
                &mut stack,
                &mut ops_left,
                budget,
            )?;
        } else {
            let mut glyph = Recorder::with_capacity(16);
            let mut interpreter = Interpreter::<F, _, _>::new(
                source,
                &mut glyph,
                fd,
                nohint,
                &mut stack,
                &mut ops_left,
            );
            interpreter.run(key, data)?;
            let width = interpreter.width;
            let rec = rec.as_mut().ok_or(Error)?;
            if !rec.merge(glyph) {
                chars[gid] = flatten_glyph::<F>(
                    source,
                    key,
                    fd,
                    data,
                    nohint,
                    &mut stack,
                    &mut ops_left,
                    budget,
                )?;
            } else {
                if rec.retained > max_retained {
                    return Err(Error);
                }
                roots.push(key);
                widths.insert(orig, width);
            }
        }
    }
    let mut globals = Vec::new();
    let mut locals = vec![Vec::new(); source.fds.len()];
    if let Some(mut rec) = rec {
        if nohint {
            rec.remove_hint_calls();
        }
        let mut used = rec.closure(&roots)?;
        used.sort_unstable_by_key(|program| remap_order(*program));
        let mut remap = FastHashMap::default();
        let mut known = Sharing::default();
        let single_fd = source.fds.len() == 1;
        let mut shared_globals: FastHashMap<u32, Vec<Program>> = FastHashMap::default();
        for key in &used {
            match *key {
                Program::Global(_, index) => {
                    if single_fd || rec.fd_dependent(*key, &mut known) {
                        remap.insert(*key, globals.len());
                        globals.push(vec![]);
                        continue;
                    }
                    let candidates = shared_globals.entry(index).or_default();
                    if let Some(shared) = candidates
                        .iter()
                        .find(|&&other| rec.share_global(*key, other, &mut known))
                    {
                        remap.insert(*key, remap[shared]);
                    } else {
                        candidates.push(*key);
                        remap.insert(*key, globals.len());
                        globals.push(vec![]);
                    }
                }
                Program::Local(fd, _) => {
                    remap.insert(*key, locals[fd as usize].len());
                    locals[fd as usize].push(vec![]);
                }
                _ => (),
            }
        }
        let counts: Vec<_> = locals.iter().map(Vec::len).collect();
        let mut written_globals = vec![false; globals.len()];
        for (&key, &new) in &remap {
            if matches!(key, Program::Global(..)) {
                if written_globals[new] {
                    continue;
                }
                written_globals[new] = true;
            }
            let bytes = rec.encode(key, &remap, globals.len(), &counts)?;
            budget.charge(&bytes)?;
            match key {
                Program::Global(_, _) => globals[new] = bytes,
                Program::Local(fd, _) => locals[fd as usize][new] = bytes,
                _ => (),
            }
        }
        for &(new, old) in &plan.new_to_old_gid_list {
            let orig = old.to_u32();
            let Some(&width) = widths.get(&orig) else {
                continue;
            };
            let mut out = Vec::new();
            if nohint {
                if let Some(width) = width {
                    encoding::encode(&mut out, width, false)?;
                }
            }
            out.extend(rec.encode(Program::Glyph(orig), &remap, globals.len(), &counts)?);
            budget.charge(&out)?;
            chars[new.to_u32() as usize] = out;
        }
    }
    Ok(Programs {
        chars,
        globals,
        locals,
    })
}

#[allow(clippy::too_many_arguments)]
fn flatten_glyph<F: CffFlavor>(
    source: &Source,
    key: Program,
    fd: usize,
    data: &[u8],
    nohint: bool,
    stack: &mut Vec<Value>,
    ops_left: &mut usize,
    budget: &mut Budget,
) -> Result<Vec<u8>> {
    let mut actions = Flattener::with_limit(budget.remaining());
    let mut interpreter =
        Interpreter::<F, _, _>::new(source, &mut actions, fd, nohint, stack, ops_left);
    interpreter.run(key, data)?;
    let initial_ivs = interpreter.initial_variation_index();
    let width = interpreter.width;
    let out = charstring::flatten(&actions.commands, width, F::CFF2, initial_ivs)?;
    budget.charge(&out)?;
    Ok(out)
}

fn sid_args(op: u16) -> usize {
    if matches!(
        op,
        OP_VERSION
            | OP_NOTICE
            | OP_FULL_NAME
            | OP_FAMILY_NAME
            | OP_WEIGHT
            | OP_COPYRIGHT
            | OP_POST_SCRIPT
            | OP_BASE_FONT_NAME
            | OP_FONT_NAME
    ) {
        1
    } else if op == OP_ROS {
        2
    } else {
        0
    }
}
fn map_sids<'a>(
    entries: &[Entry<'a>],
    map: &mut FastHashMap<usize, usize>,
    strings: &mut Vec<Vec<u8>>,
    source: &Source,
    budget: &mut Budget,
) -> Result<Vec<Entry<'a>>> {
    let mut out = entries.to_vec();
    for e in &mut out {
        let count = sid_args(e.op);
        if count == 0 {
            continue;
        }
        for i in 0..count {
            let sid = dict::uint(*e.args.get(i).ok_or(Error)?)?;
            let new = remap_sid(sid, map, strings, source, budget)?;
            e.args[i] = new as f64;
        }
        let mut raw = Vec::new();
        for &v in &e.args {
            encoding::encode(&mut raw, v, true)?;
        }
        encoding::emit_op(&mut raw, e.op);
        e.raw = raw.into();
    }
    Ok(out)
}
fn remap_sid(
    sid: usize,
    map: &mut FastHashMap<usize, usize>,
    strings: &mut Vec<Vec<u8>>,
    source: &Source,
    budget: &mut Budget,
) -> Result<usize> {
    if sid < 391 {
        return Ok(sid);
    }
    match map.entry(sid) {
        std::collections::hash_map::Entry::Occupied(entry) => Ok(*entry.get()),
        std::collections::hash_map::Entry::Vacant(entry) => {
            let new = strings
                .len()
                .checked_add(391)
                .filter(|&i| i <= 65535)
                .ok_or(Error)?;
            let string = source.strings.get(sid - 391).ok_or(Error)?;
            budget.charge(string)?;
            strings.push(string.to_vec());
            entry.insert(new);
            Ok(new)
        }
    }
}

fn charset(codes: &[usize]) -> Result<Vec<u8>> {
    let mut raw = vec![0];
    for &sid in codes.iter().skip(1) {
        raw.extend(u16::try_from(sid).map_err(|_| Error)?.to_be_bytes());
    }
    for format in [1, 2] {
        let mut ranges = vec![format];
        let mut i = 1;
        while i < codes.len() {
            let start = i;
            let max = if format == 1 { 255 } else { 65535 };
            while i + 1 < codes.len() && codes[i + 1] == codes[i] + 1 && i - start < max {
                i += 1;
            }
            ranges.extend(
                u16::try_from(codes[start])
                    .map_err(|_| Error)?
                    .to_be_bytes(),
            );
            if format == 1 {
                ranges.push((i - start) as u8);
            } else {
                ranges.extend(((i - start) as u16).to_be_bytes());
            }
            i += 1;
        }
        if ranges.len() < raw.len() {
            raw = ranges;
        }
    }
    Ok(raw)
}

fn encoding(source: &Source, old_gids: &[usize], codes: &[usize]) -> Result<Option<Vec<u8>>> {
    let offset = dict::offset(&source.top, OP_ENCODING, 0)?.unwrap_or(0);
    if offset <= 1 {
        return Ok(None);
    }
    let enc = source.font.encoding().ok_or(Error)?;
    let mut by_gid: FastHashMap<usize, Vec<u8>> = FastHashMap::default();
    for code in 0..=255 {
        if let Some(gid) = enc.map(code) {
            by_gid.entry(gid.to_u32() as usize).or_default().push(code);
        }
    }
    let mut primary = Vec::new();
    let mut supplements = Vec::new();
    for (gid, &old) in old_gids.iter().enumerate().skip(1) {
        let Some(chars) = by_gid.get(&old) else {
            continue;
        };
        let first = if primary.len() == gid - 1 && primary.len() < 255 {
            primary.push(chars[0]);
            1
        } else {
            0
        };
        for &code in &chars[first..] {
            supplements.push((code, codes[gid]));
        }
    }
    let mut out = vec![
        if supplements.is_empty() { 0 } else { 128 },
        primary.len() as u8,
    ];
    out.extend(primary);
    if !supplements.is_empty() {
        out.push(u8::try_from(supplements.len()).map_err(|_| Error)?);
        for (code, sid) in supplements {
            out.push(code);
            out.extend(u16::try_from(sid).map_err(|_| Error)?.to_be_bytes());
        }
    }
    Ok(Some(out))
}

fn fdselect(fds: &[usize], cff2: bool) -> Result<Vec<u8>> {
    let mut ranges = Vec::new();
    for (i, &fd) in fds.iter().enumerate() {
        if i == 0 || fd != fds[i - 1] {
            ranges.push((i, fd));
        }
    }
    if fds.iter().any(|&fd| fd > 255) || fds.len() > 65535 || ranges.len() > 65535 {
        if !cff2 {
            return Err(Error);
        }
        let mut out = vec![4];
        out.extend(
            u32::try_from(ranges.len())
                .map_err(|_| Error)?
                .to_be_bytes(),
        );
        for (gid, fd) in ranges {
            out.extend(u32::try_from(gid).map_err(|_| Error)?.to_be_bytes());
            out.extend(u16::try_from(fd).map_err(|_| Error)?.to_be_bytes());
        }
        out.extend(u32::try_from(fds.len()).map_err(|_| Error)?.to_be_bytes());
        return Ok(out);
    }
    // HarfBuzz never emits format 0 (CFF_SERIALIZE_FDSELECT_0 is disabled), even
    // when it would be smaller, so always use format 3 to match its output.
    let mut out = vec![3];
    out.extend((ranges.len() as u16).to_be_bytes());
    for (gid, fd) in ranges {
        out.extend((gid as u16).to_be_bytes());
        out.push(fd as u8);
    }
    out.extend((fds.len() as u16).to_be_bytes());
    Ok(out)
}

fn rewrite(entries: &[Entry], replacements: &[(u16, Option<Vec<u8>>)]) -> Vec<u8> {
    let mut out = Vec::new();
    for e in entries {
        if !replacements.iter().any(|r| r.0 == e.op) {
            out.extend(e.raw.as_ref());
        }
    }
    for (_, bytes) in replacements {
        if let Some(bytes) = bytes {
            out.extend(bytes);
        }
    }
    out
}

pub(super) fn assemble<F: CffFlavor>(
    source: &Source,
    plan: &Plan,
    programs: Programs,
    budget: &mut Budget,
) -> Result<Vec<u8>> {
    let nohint = plan
        .subset_flags
        .contains(SubsetFlags::SUBSET_FLAGS_NO_HINTING);
    let old_gids = gid_list(plan);
    let mut fd_map = BTreeMap::new();
    let old_fds = old_gids
        .iter()
        .map(|&g| source.fd(GlyphId::new(g as u32)))
        .collect::<Result<Vec<_>>>()?;
    for &fd in &old_fds {
        fd_map.insert(fd, 0);
    }
    for (new, (_, idx)) in fd_map.iter_mut().enumerate() {
        *idx = new;
    }
    let fds: Vec<_> = old_fds.iter().map(|fd| fd_map[fd]).collect();
    let mut strings = Vec::new();
    let mut sid_map = FastHashMap::default();
    let mut codes = vec![0];
    if !F::CFF2 {
        let cs = source.font.charset().ok_or(Error)?;
        // Range-based charsets require a linear scan for each random lookup.
        // Decode them once because old_gids can be in arbitrary output order.
        let source_codes: Vec<_> = cs.iter().map(|(_, sid)| sid.to_u16() as usize).collect();
        for &old in old_gids.iter().skip(1) {
            let code = *source_codes.get(old).ok_or(Error)?;
            codes.push(if source.cid {
                code
            } else {
                remap_sid(code, &mut sid_map, &mut strings, source, budget)?
            });
        }
    }
    let top = if F::CFF2 {
        source.top.clone()
    } else {
        map_sids(&source.top, &mut sid_map, &mut strings, source, budget)?
    };
    let font_dicts = fd_map
        .keys()
        .map(|&fd| {
            map_sids(
                &source.fds[fd].entries,
                &mut sid_map,
                &mut strings,
                source,
                budget,
            )
        })
        .collect::<Result<Vec<_>>>()?;
    if !F::CFF2 && source.names.is_empty() {
        return Err(Error);
    }
    let string_index = encoding::IndexLayout::new(&strings, false)?;
    let global_index = encoding::IndexLayout::new(&programs.globals, F::CFF2)?;
    let char_index = encoding::IndexLayout::new(&programs.chars, F::CFF2)?;
    // FDSelect is optional in CFF2 when there is a single Font DICT. Like
    // HarfBuzz, only emit it if the source has one. CFF1 CID fonts require it.
    let has_fdselect = !F::CFF2 || dict::offset(&source.top, OP_FD_SELECT, 0)?.is_some();
    let select = if has_fdselect {
        fdselect(&fds, F::CFF2)?
    } else {
        Vec::new()
    };
    let charset = if F::CFF2 { vec![] } else { charset(&codes)? };
    let enc = if F::CFF2 || source.cid {
        None
    } else {
        encoding(source, &old_gids, &codes)?
    };
    let mut privates = Vec::new();
    let mut private_sizes = Vec::new();
    for &fd in fd_map.keys() {
        let entries: Vec<_> = source
            .private(fd)?
            .into_iter()
            .filter(|e| !nohint || !dict::is_hint(e.op))
            .collect();
        let has_subrs = !programs.locals[fd].is_empty();
        let base = rewrite(&entries, &[(OP_SUBRS, None)]);
        let mut bytes = base;
        if has_subrs {
            let size = bytes.len().checked_add(6).ok_or(Error)?;
            bytes.extend(dict::replacement(OP_SUBRS, &[size])?);
        }
        private_sizes.push(bytes.len());
        budget.charge(&bytes)?;
        if has_subrs {
            encoding::IndexLayout::new(&programs.locals[fd], F::CFF2)?
                .write(&mut bytes, &programs.locals[fd]);
        }
        privates.push(bytes);
    }
    let var_store = if F::CFF2 {
        dict::offset(&top, OP_VSTORE, 0)?
            .map(|offset| {
                let data = source.font.data();
                let size = u16::from_be_bytes(
                    data.get(offset..offset + 2)
                        .ok_or(Error)?
                        .try_into()
                        .map_err(|_| Error)?,
                ) as usize;
                data.get(offset..offset.checked_add(size + 2).ok_or(Error)?)
                    .ok_or(Error)
            })
            .transpose()?
    } else {
        None
    };
    // Fixed-width DICT links make the second pass independent of offset magnitudes.
    let make_dicts = |base: usize| -> Result<(Vec<u8>, Vec<u8>, usize)> {
        let mut offsets = Vec::new();
        let mut pos = base;
        for private in &privates {
            offsets.push(pos);
            pos = pos.checked_add(private.len()).ok_or(Error)?;
        }
        let cs = pos;
        pos = pos.checked_add(char_index.size).ok_or(Error)?;
        let fdselect_pos = pos;
        pos = pos.checked_add(select.len()).ok_or(Error)?;
        let charset_pos = pos;
        pos = pos.checked_add(charset.len()).ok_or(Error)?;
        let enc_pos = pos;
        pos = pos
            .checked_add(enc.as_ref().map_or(0, Vec::len))
            .ok_or(Error)?;
        let vstore_pos = pos;
        pos = pos
            .checked_add(var_store.as_ref().map_or(0, |v| v.len()))
            .ok_or(Error)?;
        let fdarray_pos = pos;
        let mut fdarray = Vec::new();
        for ((_, &new), entries) in fd_map.iter().zip(&font_dicts) {
            fdarray.push(rewrite(
                entries,
                &[(
                    OP_PRIVATE,
                    Some(dict::replacement(
                        OP_PRIVATE,
                        &[private_sizes[new], offsets[new]],
                    )?),
                )],
            ));
        }
        let fdarray = if F::CFF2 || source.cid {
            encoding::index(&fdarray, F::CFF2)?
        } else {
            vec![]
        };
        let mut replacements = vec![(
            OP_CHARSTRINGS,
            Some(dict::replacement(OP_CHARSTRINGS, &[cs])?),
        )];
        if F::CFF2 || source.cid {
            replacements.extend([
                (
                    OP_FD_ARRAY,
                    Some(dict::replacement(OP_FD_ARRAY, &[fdarray_pos])?),
                ),
                (
                    OP_FD_SELECT,
                    has_fdselect
                        .then(|| dict::replacement(OP_FD_SELECT, &[fdselect_pos]))
                        .transpose()?,
                ),
            ]);
        } else {
            let private_size = *private_sizes.first().ok_or(Error)?;
            let offset = *offsets.first().ok_or(Error)?;
            replacements.push((
                OP_PRIVATE,
                Some(dict::replacement(OP_PRIVATE, &[private_size, offset])?),
            ));
        }
        if !F::CFF2 {
            replacements.push((
                OP_CHARSET,
                Some(dict::replacement(OP_CHARSET, &[charset_pos])?),
            ));
            if enc.is_some() {
                replacements.push((
                    OP_ENCODING,
                    Some(dict::replacement(OP_ENCODING, &[enc_pos])?),
                ));
            }
        }
        if var_store.is_some() {
            replacements.push((
                OP_VSTORE,
                Some(dict::replacement(OP_VSTORE, &[vstore_pos])?),
            ));
        }
        let size = pos.checked_add(fdarray.len()).ok_or(Error)?;
        Ok((rewrite(&top, &replacements), fdarray, size))
    };
    let (dummy, _, _) = make_dicts(0)?;
    let base = if F::CFF2 {
        5 + dummy.len() + global_index.size
    } else {
        4 + source.names.len()
            + encoding::index(&[dummy], false)?.len()
            + string_index.size
            + global_index.size
    };
    let (top, fdarray, size) = make_dicts(base)?;
    let mut out = Vec::with_capacity(size);
    if F::CFF2 {
        out.extend([2, 0, 5]);
        out.extend(u16::try_from(top.len()).map_err(|_| Error)?.to_be_bytes());
        out.extend(top);
    } else {
        out.extend([1, 0, 4, 4]);
        // Copy the Name INDEX verbatim, matching HarfBuzz's `c->embed(*nameIndex)`.
        out.extend(source.names);
        out.extend(encoding::index(&[top], false)?);
        string_index.write(&mut out, &strings);
    }
    global_index.write(&mut out, &programs.globals);
    for bytes in privates {
        out.extend(bytes);
    }
    char_index.write(&mut out, &programs.chars);
    out.extend(select);
    out.extend(charset);
    if let Some(enc) = enc {
        out.extend(enc);
    }
    if let Some(v) = var_store {
        out.extend(v);
    }
    out.extend(fdarray);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::{
        all_source_programs_reachable, can_copy_identity_programs, copy_identity_programs,
        index_contains, remap_order, Budget, Index, Program, Result,
    };
    use crate::{
        cff::source::{Cff1, Cff2, CffFlavor, Source},
        Plan, SubsetFlags,
    };
    use read_fonts::{types::GlyphId, FontRef, TableProvider};

    // A minimal name-keyed CFF with custom charstrings and standard A..E SIDs.
    fn closure_font(chars: &[Vec<u8>]) -> Vec<u8> {
        let mut charset = vec![0];
        for sid in 34..34 + chars.len() as u16 - 1 {
            charset.extend(sid.to_be_bytes());
        }
        closure_font_with_charset(chars, &charset)
    }

    fn closure_font_with_charset(chars: &[Vec<u8>], charset: &[u8]) -> Vec<u8> {
        use crate::cff::encoding;
        name_keyed_font(
            &encoding::index(chars, false).unwrap(),
            &[0, 0],
            &[0, 0],
            charset,
        )
    }

    fn name_keyed_font(
        charstrings: &[u8],
        strings: &[u8],
        globals: &[u8],
        charset: &[u8],
    ) -> Vec<u8> {
        use crate::cff::{dict, encoding};
        let names = encoding::index(&[b"Closure".to_vec()], false).unwrap();
        let make_top = |charset, charstrings| {
            let mut top = dict::replacement(15, &[charset]).unwrap();
            top.extend(dict::replacement(17, &[charstrings]).unwrap());
            encoding::index(&[top], false).unwrap()
        };
        let top_size = make_top(0, 0).len();
        let charset_offset = 4 + names.len() + top_size + strings.len() + globals.len();
        let mut bytes = vec![1, 0, 4, 4];
        bytes.extend(names);
        bytes.extend(make_top(charset_offset, charset_offset + charset.len()));
        bytes.extend(strings);
        bytes.extend(globals);
        bytes.extend(charset);
        bytes.extend(charstrings);
        bytes
    }

    #[test]
    fn closure_does_not_expand_nested_seac_components() {
        // E uses A and B; A in turn uses C and D, which must not enter closure.
        let bytes = closure_font(&[
            vec![14],
            vec![139, 139, 206, 207, 14],
            vec![14],
            vec![14],
            vec![14],
            vec![139, 139, 204, 205, 14],
        ]);
        let source = Source::new(&bytes).unwrap();
        let mut glyphs = [GlyphId::new(5)].into_iter().collect();
        super::closure(&source, &mut glyphs).unwrap();
        assert_eq!(
            glyphs.iter().map(GlyphId::to_u32).collect::<Vec<_>>(),
            [1, 2, 5]
        );
    }

    #[test]
    fn closure_continues_after_a_failing_glyph() {
        // A underflows at callsubr; B still contributes C and D.
        let bytes = closure_font(&[
            vec![14],
            vec![10, 14],
            vec![139, 139, 206, 207, 14],
            vec![14],
            vec![14],
        ]);
        let source = Source::new(&bytes).unwrap();
        let mut glyphs = [GlyphId::new(1), GlyphId::new(2)].into_iter().collect();
        super::closure(&source, &mut glyphs).unwrap();
        assert_eq!(
            glyphs.iter().map(GlyphId::to_u32).collect::<Vec<_>>(),
            [1, 2, 3, 4]
        );
    }

    #[test]
    fn closure_resolves_seac_components_in_one_charset_pass() {
        const NUM_SEAC_GLYPHS: u32 = 20_000;
        const NUM_RANGES: usize = 100_000;
        // notdef, the seac glyphs, then A and B (plus a duplicate A that must
        // not override the first A's GID, and a SID 0 glyph that must stay
        // unresolved for unencoded seac codes).
        let mut chars = vec![vec![14]];
        for i in 0..NUM_SEAC_GLYPHS {
            // Every fourth glyph asks for C (only past num_glyphs) or unencoded
            // code 0 instead of B.
            let accent = match i % 8 {
                3 => 206, // C (SID 36)
                7 => 139, // code 0 (SID 0)
                _ => 205, // B (SID 35)
            };
            chars.push(vec![139, 139, 204, accent, 14]);
        }
        chars.extend([vec![14], vec![14], vec![14], vec![14]]);
        let mut ranges = vec![[1, 0, 0]; NUM_RANGES];
        ranges[NUM_SEAC_GLYPHS as usize] = [0, 34, 1];
        ranges[NUM_SEAC_GLYPHS as usize + 1] = [0, 34, 0];
        ranges[NUM_SEAC_GLYPHS as usize + 2] = [0, 0, 0];
        // A trailing range at the end (past the glyph count) naming C must not
        // resolve and must not be scanned on every lookup.
        ranges[NUM_RANGES - 1] = [0, 36, 0];
        let mut charset = vec![1];
        charset.extend(ranges.concat());
        let bytes = closure_font_with_charset(&chars, &charset);
        let source = Source::new(&bytes).unwrap();
        let mut glyphs = (1..=NUM_SEAC_GLYPHS).map(GlyphId::new).collect();
        super::closure(&source, &mut glyphs).unwrap();
        assert_eq!(
            glyphs.iter().map(GlyphId::to_u32).collect::<Vec<_>>(),
            (1..=NUM_SEAC_GLYPHS + 2).collect::<Vec<_>>()
        );
    }

    fn identity_plan(glyph_count: u32) -> Plan {
        let mut plan = Plan {
            font_num_glyphs: glyph_count as usize,
            num_output_glyphs: glyph_count as usize,
            subset_flags: SubsetFlags::SUBSET_FLAGS_NOTDEF_OUTLINE,
            ..Default::default()
        };
        plan.new_to_old_gid_list = (0..glyph_count)
            .map(|gid| {
                let gid = GlyphId::new(gid);
                (gid, gid)
            })
            .collect();
        plan
    }

    #[test]
    fn global_remapping_is_source_index_major() {
        let mut programs = [
            Program::Global(0, 8),
            Program::Global(3, 2),
            Program::Global(1, 2),
        ];
        programs.sort_unstable_by_key(|program| remap_order(*program));
        assert_eq!(
            programs,
            [
                Program::Global(1, 2),
                Program::Global(3, 2),
                Program::Global(0, 8),
            ]
        );
    }

    #[test]
    fn index_search_does_not_scan_past_the_last_object() {
        assert!(!index_contains(&Index::Empty, 14));
        for cff2 in [false, true] {
            let mut bytes = if cff2 { vec![0; 4] } else { vec![0; 2] };
            bytes.push(14);
            let empty_with_trailing_endchar = Index::new(&bytes, cff2).unwrap();
            assert!(!index_contains(&empty_with_trailing_endchar, 14));
        }

        // One-byte offsets [1, 2] delimit the single-byte object. The final
        // byte belongs to the table data following the INDEX.
        let index_with_trailing_byte = Index::new(&[0, 1, 1, 1, 2, 14, 29], false).unwrap();
        assert!(index_contains(&index_with_trailing_byte, 14));
        assert!(!index_contains(&index_with_trailing_byte, 29));
    }

    #[test]
    fn index_search_scans_valid_objects_when_the_last_offset_is_invalid() {
        for cff2 in [false, true] {
            // The first object contains endchar. The second object's final
            // offset is either zero or beyond the available data.
            for last in [0, 4] {
                let mut bytes = if cff2 { vec![0, 0, 0, 2] } else { vec![0, 2] };
                bytes.extend([1, 1, 2, last, 14]);
                let index = Index::new(&bytes, cff2).unwrap();
                assert_eq!(index.get(0), Some(&[14][..]));
                assert!(index.get(1).is_none());
                assert!(index_contains(&index, 14));
                assert!(!index_contains(&index, 29));
            }
        }
    }

    #[test]
    fn identity_program_copy_is_limited_to_unmodified_full_subsets() {
        for (font_bytes, tag) in [
            (
                include_bytes!("../../test-data/fonts/SourceSansPro-Regular.otf").as_slice(),
                read_fonts::types::Tag::new(b"CFF "),
            ),
            (
                include_bytes!("../../test-data/fonts/AdobeVFPrototype.otf").as_slice(),
                read_fonts::types::Tag::new(b"CFF2"),
            ),
        ] {
            let font = FontRef::new(font_bytes).unwrap();
            let source = Source::new(font.data_for_tag(tag).unwrap().as_bytes()).unwrap();
            let mut plan = identity_plan(source.font.num_glyphs());

            assert!(can_copy_identity_programs(&source, &plan));
            let copied =
                copy_identity_programs(&source, &mut Budget::new(source.font.data())).unwrap();
            assert_eq!(
                copied.chars.len(),
                source.font.charstrings().count() as usize
            );
            assert_eq!(
                copied.globals.len(),
                source.font.global_subrs().count() as usize
            );
            assert_eq!(copied.locals.len(), source.fds.len());

            plan.subset_flags |= SubsetFlags::SUBSET_FLAGS_NO_HINTING;
            assert!(!can_copy_identity_programs(&source, &plan));
            plan.subset_flags =
                SubsetFlags::SUBSET_FLAGS_NOTDEF_OUTLINE | SubsetFlags::SUBSET_FLAGS_DESUBROUTINIZE;
            assert!(!can_copy_identity_programs(&source, &plan));
            plan.subset_flags = SubsetFlags::default();
            assert!(!can_copy_identity_programs(&source, &plan));
        }
    }

    // A minimal CFF2 with one empty Font DICT.
    fn cff2_font(global_subrs: &[u8], charstrings: &[u8]) -> Vec<u8> {
        use crate::cff::{dict, encoding};
        let make_top = |charstrings, fd_array| {
            let mut top = dict::replacement(17, &[charstrings]).unwrap();
            top.extend(dict::replacement(0x124, &[fd_array]).unwrap());
            top
        };
        let charstrings_offset = 5 + make_top(0, 0).len() + global_subrs.len();
        let top = make_top(charstrings_offset, charstrings_offset + charstrings.len());
        let mut bytes = vec![2, 0, 5];
        bytes.extend((top.len() as u16).to_be_bytes());
        bytes.extend(top);
        bytes.extend(global_subrs);
        bytes.extend(charstrings);
        bytes.extend(encoding::index(&[vec![]], true).unwrap());
        bytes
    }

    // An INDEX of `2 * copies` objects whose offsets alternate between the
    // start and the end of `data`: every even object is all of `data`, and
    // every odd object is an inverted range.
    fn aliased_index(copies: usize, data: &[u8], cff2: bool) -> Vec<u8> {
        let count = 2 * copies as u32;
        let mut bytes = if cff2 {
            count.to_be_bytes().to_vec()
        } else {
            (count as u16).to_be_bytes().to_vec()
        };
        bytes.push(3);
        let end = data.len() as u32 + 1;
        for i in 0..=count {
            let offset = if i % 2 == 0 { 1 } else { end };
            bytes.extend(&offset.to_be_bytes()[1..]);
        }
        bytes.extend(data);
        bytes
    }

    fn subset_table<F: CffFlavor>(bytes: &[u8], glyph_count: usize) -> Result<Vec<u8>> {
        let mut plan = identity_plan(glyph_count as u32);
        plan.subset_flags = SubsetFlags::default();
        let source = Source::new(bytes)?;
        let mut budget = Budget::new(bytes);
        let programs = super::programs::<F>(&source, &plan, &mut budget)?;
        super::assemble::<F>(&source, &plan, programs, &mut budget)
    }

    const SHARED_LEN: usize = 8192;
    const FEW_COPIES: usize = 8;
    const MANY_COPIES: usize = 600;

    #[test]
    fn budget_bounds_copies_of_shared_subroutines() {
        use crate::cff::encoding;
        let mut subr = vec![0; SHARED_LEN];
        subr[0] = 11;
        for copies in [FEW_COPIES, MANY_COPIES] {
            let mut calls = Vec::new();
            for i in 0..copies {
                encoding::integer(&mut calls, 2 * i as i32 - encoding::bias(2 * copies));
                calls.push(29);
            }
            let bytes = cff2_font(
                &aliased_index(copies, &subr, true),
                &encoding::index(&[vec![], calls], true).unwrap(),
            );
            let subset = subset_table::<Cff2>(&bytes, 2);
            if copies == MANY_COPIES {
                assert!(subset.is_err());
                continue;
            }
            let subset = subset.unwrap();
            let source = Source::new(&subset).unwrap();
            let subrs = source.font.global_subrs();
            assert_eq!(subrs.count() as usize, copies);
            assert!((0..copies).all(|i| subrs.get(i) == Some(&subr[..])));
        }
    }

    #[test]
    fn budget_bounds_copies_of_shared_charstrings() {
        let mut glyph = vec![0; SHARED_LEN];
        glyph[0] = 11;
        for copies in [FEW_COPIES, MANY_COPIES] {
            let bytes = cff2_font(&[0; 4], &aliased_index(copies, &glyph, true));
            let subset = subset_table::<Cff2>(&bytes, 2 * copies);
            if copies == MANY_COPIES {
                assert!(subset.is_err());
                continue;
            }
            let subset = subset.unwrap();
            let source = Source::new(&subset).unwrap();
            let chars = source.font.charstrings();
            assert_eq!(chars.count() as usize, 2 * copies);
            assert!((1..copies).all(|i| chars.get(2 * i) == Some(&glyph[..])));
        }
    }

    #[test]
    fn budget_bounds_copies_of_shared_strings() {
        use crate::cff::encoding;
        let name = vec![b'a'; SHARED_LEN];
        for copies in [FEW_COPIES, MANY_COPIES] {
            let mut charset = vec![0];
            for i in 0..copies as u16 {
                charset.extend((391 + 2 * i).to_be_bytes());
            }
            let chars = encoding::index(&vec![vec![14]; copies + 1], false).unwrap();
            let bytes = name_keyed_font(
                &chars,
                &aliased_index(copies, &name, false),
                &[0, 0],
                &charset,
            );
            let subset = subset_table::<Cff1>(&bytes, copies + 1);
            if copies == MANY_COPIES {
                assert!(subset.is_err());
                continue;
            }
            let subset = subset.unwrap();
            let source = Source::new(&subset).unwrap();
            assert_eq!(source.strings.count() as usize, copies);
            assert!((0..copies).all(|i| source.strings.get(i) == Some(&name[..])));
        }
    }

    #[test]
    fn budget_charges_empty_objects() {
        let mut budget = Budget::new(&[]);
        assert_eq!(budget.remaining(), super::MAX_SUBSET_TABLE_SIZE_MIN);
        assert!(budget.charge(&[]).is_ok());
        assert_eq!(budget.remaining(), super::MAX_SUBSET_TABLE_SIZE_MIN - 1);

        let mut tiny = Budget(1);
        assert!(tiny.charge(&[]).is_ok());
        assert!(tiny.charge(&[]).is_err());
    }

    #[test]
    fn closure_bounds_aliased_charstring_bytes() {
        use crate::cff::encoding;
        // Ten aliased charstrings each spanning 8,192 bytes exceed the table size.
        let glyph = vec![11; SHARED_LEN];
        let globals = encoding::index(&[vec![14]], false).unwrap();
        let bytes = name_keyed_font(&aliased_index(10, &glyph, false), &[0, 0], &globals, &[0]);
        let source = Source::new(&bytes).unwrap();
        let mut glyphs = (0..10).map(|i| GlyphId::new(2 * i)).collect();
        assert!(super::closure(&source, &mut glyphs).is_err());
    }

    // Glyphs 9 to 8 + `heavy` call global subroutines that execute ~189,208
    // operators and operands (within MAX_GLYPH_OPS = 200,000), and end in a
    // seac of one of the glyphs 1 to 8.
    fn shared_subr_font(heavy: u16) -> Vec<u8> {
        use crate::cff::encoding;
        let mut cmd = vec![139; 46];
        cmd.push(21);
        let work = [cmd.repeat(10), vec![11]].concat();
        let calls = [[32, 29].repeat(400), vec![11]].concat();
        let mut chars = vec![vec![14]; 9];
        chars.extend((0..heavy).map(|i| {
            let code = 204 + (i % 8) as u8;
            vec![33, 29, 139, 139, code, code, 14]
        }));
        let mut charset = vec![0];
        for sid in 34..34 + chars.len() as u16 - 1 {
            charset.extend(sid.to_be_bytes());
        }
        name_keyed_font(
            &encoding::index(&chars, false).unwrap(),
            &[0, 0],
            &encoding::index(&[work, calls], false).unwrap(),
            &charset,
        )
    }

    #[test]
    fn closure_fails_when_the_glyphs_execute_too_much() {
        // Two heavy glyphs stay well within the 2^25 floor, while 178 heavy
        // glyphs (~33.7M ops) exceed it.
        let bytes = shared_subr_font(2);
        let source = Source::new(&bytes).unwrap();
        let mut glyphs = (9..11).map(GlyphId::new).collect();
        super::closure(&source, &mut glyphs).unwrap();
        assert_eq!(
            glyphs.iter().map(GlyphId::to_u32).collect::<Vec<_>>(),
            [1, 2, 9, 10]
        );

        let heavy = 178u16;
        let bytes = shared_subr_font(heavy);
        let source = Source::new(&bytes).unwrap();
        let mut glyphs = (9..9 + heavy as u32).map(GlyphId::new).collect();
        assert!(super::closure(&source, &mut glyphs).is_err());

        // Plan records the closure exhaustion so CFF subsetting fails immediately.
        use crate::{subset_font, SubsetError};
        use read_fonts::types::Tag;
        use write_fonts::FontBuilder;
        let num_glyphs = 9 + heavy;
        let mut maxp = [0u8, 0, 0x50, 0, 0, 0];
        maxp[4..6].copy_from_slice(&num_glyphs.to_be_bytes());
        let font_bytes = FontBuilder::new()
            .add_raw(Tag::new(b"maxp"), &maxp[..])
            .add_raw(Tag::new(b"CFF "), bytes)
            .build();
        let font = FontRef::new(&font_bytes).unwrap();
        let gids: read_fonts::collections::IntSet<GlyphId> =
            (9..num_glyphs as u32).map(GlyphId::new).collect();
        let plan = Plan::new(
            &gids,
            &Default::default(),
            &font,
            SubsetFlags::SUBSET_FLAGS_DEFAULT,
            &Default::default(),
            &Default::default(),
            &Default::default(),
            &Default::default(),
            &Default::default(),
        );
        assert!(plan.layout_ops_exceeded.contains(Tag::new(b"CFF ")));
        assert!(matches!(
            subset_font(&font, &plan),
            Err(SubsetError::SubsetTableError(tag)) if tag == Tag::new(b"CFF ")
        ));
    }

    #[test]
    fn programs_fail_when_the_glyphs_execute_too_much() {
        for flags in [
            SubsetFlags::SUBSET_FLAGS_NOTDEF_OUTLINE,
            SubsetFlags::SUBSET_FLAGS_DEFAULT,
            SubsetFlags::SUBSET_FLAGS_DESUBROUTINIZE,
        ] {
            let programs = |heavy| {
                let bytes = shared_subr_font(heavy);
                let source = Source::new(&bytes).unwrap();
                let mut plan = identity_plan(9 + heavy as u32);
                plan.subset_flags = flags;
                // Isolate the charstring op budget from the materialized-bytes
                // Budget, which would otherwise reject the flattened output first.
                let mut budget = Budget(usize::MAX);
                super::programs::<Cff1>(&source, &plan, &mut budget)
                    .map(|programs| programs.chars.len())
            };
            assert_eq!(programs(2).ok(), Some(11));
            assert!(programs(178).is_err());
        }
    }

    #[test]
    fn identity_program_copy_supports_multiple_font_dicts() {
        let font = FontRef::new(include_bytes!(
            "../../test-data/fonts/SourceHanSans-Regular_subset.otf"
        ))
        .unwrap();
        let source = Source::new(font.cff().unwrap().offset_data().as_bytes()).unwrap();
        assert!(source.fds.len() > 1);

        let plan = identity_plan(source.font.num_glyphs());
        let mut ops_left = super::charstring::max_ops(source.font.data().len());
        assert!(all_source_programs_reachable::<Cff1>(&source, &plan, &mut ops_left).unwrap());
    }

    #[test]
    fn empty_output_glyphs_fails_instead_of_panicking() {
        use crate::{subset_font, SubsetError};
        use read_fonts::types::Tag;
        use write_fonts::FontBuilder;

        for (font_bytes, tag, cff2) in [
            (
                include_bytes!("../../test-data/fonts/SourceSansPro-Regular.otf").as_slice(),
                Tag::new(b"CFF "),
                false,
            ),
            (
                include_bytes!("../../test-data/fonts/AdobeVFPrototype.otf").as_slice(),
                Tag::new(b"CFF2"),
                true,
            ),
        ] {
            let font = FontRef::new(font_bytes).unwrap();
            let empty_plan = Plan::default();
            assert!(matches!(
                crate::cff::subset_data(&font, &empty_plan, cff2),
                Err(SubsetError::SubsetTableError(t)) if t == tag
            ));
        }

        // End-to-end with a CFF1 font whose maxp declares 0 glyphs:
        let src = FontRef::new(include_bytes!(
            "../../test-data/fonts/SourceSansPro-Regular.otf"
        ))
        .unwrap();
        let mut builder = FontBuilder::new();
        builder.add_raw(
            Tag::new(b"CFF "),
            src.data_for_tag(Tag::new(b"CFF "))
                .unwrap()
                .as_bytes()
                .to_vec(),
        );
        builder.add_raw(Tag::new(b"maxp"), vec![0, 0, 0x50, 0, 0, 0]);
        let bytes = builder.build();
        let font = FontRef::new(&bytes).unwrap();
        let empty_tags = read_fonts::collections::IntSet::empty();
        let plan = Plan::new(
            &read_fonts::collections::IntSet::empty(),
            &read_fonts::collections::IntSet::empty(),
            &font,
            SubsetFlags::default(),
            &empty_tags,
            &empty_tags,
            &empty_tags,
            &read_fonts::collections::IntSet::empty(),
            &read_fonts::collections::IntSet::empty(),
        );
        assert_eq!(plan.num_output_glyphs, 0);
        assert!(matches!(
            subset_font(&font, &plan),
            Err(SubsetError::SubsetTableError(t)) if t == Tag::new(b"CFF ")
        ));
    }
}
