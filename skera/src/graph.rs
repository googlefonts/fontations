//! Define a graph struct that represents a serialized table
//! Implement methods to modify and reorder the graph

use crate::FastHashMap;
use crate::{
    priority_queue::PriorityQueue,
    serialize::{
        to_obj_idx, Link, LinkWidth, ObjIdx, OffsetWhence, SerializeErrorFlags, Serializer,
    },
};
use read_fonts::{collections::IntSet, types::Uint24};

mod coverage_graph;
pub(crate) mod layout;
pub(crate) mod ligature_graph;
pub(crate) mod markbasepos_graph;
pub(crate) mod pairpos_graph;

const MAX_SPACES: usize = 8000;
const MAX_VERTICES: usize = 800000;
// Total number of vertices sort_shortest_distance() may visit over the lifetime of a graph.
// Overflow resolution re-sorts the whole graph after every step and a step can grow the graph
// by a copy of a shared subgraph, so the limits on iterations and vertices alone still allow
// about a thousand sorts of a graph near MAX_VERTICES.
const MAX_SORTED_VERTICES: usize = 32 * MAX_VERTICES;
// Total number of links sort_shortest_distance() may walk over the lifetime of a graph.
// A single vertex can carry tens of thousands of links, so counting vertices alone doesn't
// bound repeated sorting after duplicating high-degree vertices.
const MAX_SORTED_LINKS: usize = 4 * MAX_SORTED_VERTICES;
// Total bytes of table data and links duplicate_vertex() may copy over the lifetime of a graph.
// Any number of parents can share one large vertex (all the MarkBasePos subtables of a lookup
// sharing one BaseArray, say) and each of them gets a copy of its own when it's split or
// isolated, so the limit on the number of vertices alone doesn't bound the memory the copies
// take or the size of the repacked table.
const MAX_DUPLICATED_BYTES: usize = 64 << 20;
// Total number of links find_space_roots_with_nested() may walk while searching below nested
// links for 32-bit roots. Different nested children can share overlapping subgraphs, so the
// size of the graph alone doesn't bound repeated searches.
const MAX_ROOT_SEARCH_LINKS: usize = 32 * MAX_VERTICES;
// Total number of links find_subgraph_size() may walk over the lifetime of a graph.
// Extension promotion and subtable splitters size many lookups/subtables that can share large
// subgraphs, so each call starts with a fresh visited set.
const MAX_SIZED_LINKS: usize = 32 * MAX_VERTICES;

#[derive(Debug)]
pub(crate) enum RepackError {
    GraphErrorOrphanedNodes,
    GraphErrorInvalidObjIndex,
    GraphErrorInvalidLinkPosition,
    GraphErrorCycleDetected,
    GraphErrorInvalidRoot,
    GraphErrorInvalidVertex,
    ErrorRepackSerialize,
    ErrorReadTable,
    ErrorSplitSubtable,
    ErrorNoResolution,
    ErrorMaxOperationsExceeded,
}

/// The 24 or 32 bit wide links of some vertices, keyed by the vertex they link to:
/// (parent, index of the link in the parent's real links).
type WideLinks = FastHashMap<ObjIdx, Vec<(ObjIdx, usize)>>;

/// Returns true for an unsigned 24 or 32 bit link, which can reach a vertex in another space.
fn is_wide_link(l: &Link) -> bool {
    matches!(l.link_width(), LinkWidth::Three | LinkWidth::Four) && !l.is_signed()
}

pub(crate) struct Overflow(u64);

impl Overflow {
    fn child(&self) -> ObjIdx {
        self.0 as ObjIdx
    }

    fn parent(&self) -> ObjIdx {
        (self.0 >> 32) as ObjIdx
    }
}

/// The overflowing links to a shared child, see Graph::process_overflows().
#[derive(Default)]
struct SharedOverflow {
    /// The number of overflowing links from each parent.
    parents: FastHashMap<ObjIdx, usize>,
    /// The number of parents a duplication of the child was last refused for.
    refused_num_parents: Option<usize>,
}

#[derive(Default, Debug)]
pub(crate) enum Parents {
    #[default]
    Empty,
    Single(ObjIdx),
    // Boxed: most vertices have a single parent, so keep the common variants small.
    Multiple(Box<FastHashMap<ObjIdx, usize>>),
}

#[derive(Clone, Debug)]
pub(crate) enum RealLinks {
    Unsorted(Vec<Link>),
    Sorted(Vec<Link>),
}

impl Default for RealLinks {
    fn default() -> Self {
        RealLinks::Sorted(Vec::new())
    }
}

impl RealLinks {
    /// Returns an immutable iterator over the links.
    fn iter(&self) -> std::slice::Iter<'_, Link> {
        match self {
            RealLinks::Unsorted(v) | RealLinks::Sorted(v) => v.iter(),
        }
    }

    /// Returns a mutable iterator over the links.
    /// links will be set to Unsorted since Link::update_position()
    /// could potentially invalidate the order of sorted links
    fn iter_mut(&mut self) -> std::slice::IterMut<'_, Link> {
        if let Self::Sorted(v) = self {
            *self = Self::Unsorted(std::mem::take(v));
        }

        match self {
            RealLinks::Unsorted(v) | RealLinks::Sorted(v) => v.iter_mut(),
        }
    }

    fn sorted_iter_mut(&mut self) -> std::slice::IterMut<'_, Link> {
        self.sort_if_needed();
        self.iter_mut()
    }

    fn is_empty(&self) -> bool {
        match self {
            RealLinks::Unsorted(v) | RealLinks::Sorted(v) => v.is_empty(),
        }
    }

    fn len(&self) -> usize {
        match self {
            RealLinks::Unsorted(v) | RealLinks::Sorted(v) => v.len(),
        }
    }

    fn sort_if_needed(&mut self) {
        if let Self::Unsorted(v) = self {
            v.sort_unstable_by_key(|link| link.position());
            *self = Self::Sorted(std::mem::take(v));
        }
    }

    fn add_link(&mut self, link: Link) {
        let tmp_state = std::mem::take(self);
        *self = match tmp_state {
            RealLinks::Unsorted(mut v) => {
                v.push(link);
                RealLinks::Unsorted(v)
            }
            RealLinks::Sorted(mut v) => {
                let still_sorted = v
                    .last()
                    .is_none_or(|last| link.position() > last.position());
                v.push(link);

                if still_sorted {
                    RealLinks::Sorted(v)
                } else {
                    RealLinks::Unsorted(v)
                }
            }
        }
    }

    fn clear(&mut self) {
        match self {
            RealLinks::Unsorted(v) | RealLinks::Sorted(v) => v.clear(),
        }
    }

    fn update_link_at_pos(&mut self, pos: u32, obj_idx: ObjIdx) -> bool {
        let link = match self {
            RealLinks::Sorted(ref mut v) => v
                .binary_search_by_key(&pos, |a| a.position())
                .ok()
                .and_then(|idx| v.get_mut(idx)),
            RealLinks::Unsorted(ref mut v) => v.iter_mut().find(|l| l.position() == pos),
        };
        if let Some(link) = link {
            link.update_obj_idx(obj_idx);
            return true;
        }

        false
    }

    /// Returns the link at index idx. Only the link's object may be changed through it, which
    /// leaves the order of the links as it is.
    fn get_mut(&mut self, idx: usize) -> Option<&mut Link> {
        match self {
            RealLinks::Unsorted(v) | RealLinks::Sorted(v) => v.get_mut(idx),
        }
    }

    fn link_index_at_position(&self, pos: u32) -> Option<ObjIdx> {
        match self {
            RealLinks::Sorted(v) => v
                .binary_search_by_key(&pos, |a| a.position())
                .ok()
                .map(|idx| v[idx].obj_idx()),
            RealLinks::Unsorted(v) => v.iter().find(|&l| l.position() == pos).map(|l| l.obj_idx()),
        }
    }

    fn extend_unsorted(&mut self, other: &[Link]) {
        if let Self::Sorted(v) = self {
            *self = Self::Unsorted(std::mem::take(v));
        }

        match self {
            RealLinks::Unsorted(v) | RealLinks::Sorted(v) => v.extend_from_slice(other),
        }
    }

    /// Removes the links whose position `map` maps to `Some(key)` and returns them
    /// with their keys, sorted by key. The remaining links keep their order.
    fn take_mapped<K: Ord>(&mut self, mut map: impl FnMut(u32) -> Option<K>) -> Vec<(K, Link)> {
        let mut taken = Vec::new();
        match self {
            RealLinks::Unsorted(v) | RealLinks::Sorted(v) => v.retain(|l| {
                let Some(key) = map(l.position()) else {
                    return true;
                };
                taken.push((key, *l));
                false
            }),
        }
        taken.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
        taken
    }
}

impl<'a> IntoIterator for &'a RealLinks {
    type Item = &'a Link;
    type IntoIter = std::slice::Iter<'a, Link>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<'a> IntoIterator for &'a mut RealLinks {
    type Item = &'a mut Link;
    type IntoIter = std::slice::IterMut<'a, Link>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter_mut()
    }
}

#[derive(Default, Debug)]
pub(crate) struct Vertex {
    head: usize,
    tail: usize,
    // real links are associated with actual offsets
    real_links: RealLinks,
    // virtual links not associated with actual offsets,
    // they exist merely to enforce an ordering constraint.
    virtual_links: Vec<Link>,

    distance: u64,
    // space, start, end, incoming_edges and incoming_virtual_edges are bounded (by MAX_SPACES,
    // the table size and the number of links) and are stored as u32 to keep vertices small.
    space: u32,
    priority: u8,
    // u32::MAX if the position doesn't fit in a u32; see update_positions().
    start: u32,
    end: u32,
    incoming_edges: u32,
    incoming_virtual_edges: u32,
    // The vertex's bytes may also be another vertex's (see Graph::duplicate_vertex), so they
    // have to be copied before they are changed.
    shares_data: bool,
    parents: Parents,
}

impl Vertex {
    fn from_object(
        head: usize,
        tail: usize,
        real_links: Vec<Link>,
        virtual_links: Vec<Link>,
    ) -> Self {
        Self {
            head,
            tail,
            real_links: RealLinks::Unsorted(real_links),
            virtual_links,
            ..Default::default()
        }
    }

    // create a copy of a vertex, children links are duplicated but parents are not
    fn duplicate(other_v: &Self) -> Self {
        Self {
            head: other_v.head,
            tail: other_v.tail,
            real_links: other_v.real_links.clone(),
            virtual_links: other_v.virtual_links.clone(),
            distance: other_v.distance,
            space: other_v.space,
            ..Default::default()
        }
    }

    pub(crate) fn table_size(&self) -> usize {
        self.tail - self.head
    }

    fn reset_parents(&mut self) {
        self.incoming_edges = 0;
        self.incoming_virtual_edges = 0;
        match &mut self.parents {
            Parents::Multiple(ref mut parents_map) => parents_map.clear(),
            _ => self.parents = Parents::Empty,
        };
    }

    fn add_parent(&mut self, parent_idx: ObjIdx, is_virtual: bool) {
        if is_virtual {
            self.incoming_virtual_edges += 1;
        }

        match &mut self.parents {
            Parents::Empty => {
                self.parents = Parents::Single(parent_idx);
                self.incoming_edges = 1;
            }
            Parents::Single(exist_parent) => {
                assert!(self.incoming_edges == 1);
                let mut parents = FastHashMap::default();
                parents.insert(*exist_parent, 1);
                parents
                    .entry(parent_idx)
                    .and_modify(|c| *c += 1)
                    .or_insert(1_usize);
                self.parents = Parents::Multiple(Box::new(parents));

                self.incoming_edges += 1;
            }
            Parents::Multiple(ref mut parents) => {
                parents
                    .entry(parent_idx)
                    .and_modify(|c| *c += 1)
                    .or_insert(1);

                self.incoming_edges += 1;
            }
        }
    }

    fn remove_parent(&mut self, parent_idx: ObjIdx, num_edges_to_remove: usize, is_virtual: bool) {
        match &mut self.parents {
            Parents::Empty => (),
            Parents::Single(single_parent) => {
                if *single_parent == parent_idx && num_edges_to_remove > 0 {
                    debug_assert_eq!(self.incoming_virtual_edges > 0, is_virtual);
                    self.incoming_edges = 0;
                    self.incoming_virtual_edges = 0;
                    self.parents = Parents::Empty;
                }
            }
            Parents::Multiple(ref mut parents_map) => {
                let Some(num_edges) = parents_map.get_mut(&parent_idx) else {
                    return;
                };

                let removed = num_edges_to_remove.min(*num_edges);
                self.incoming_edges -= removed as u32;
                if is_virtual {
                    debug_assert!(removed as u32 <= self.incoming_virtual_edges);
                    self.incoming_virtual_edges =
                        self.incoming_virtual_edges.saturating_sub(removed as u32);
                } else {
                    debug_assert!(self.incoming_virtual_edges <= self.incoming_edges);
                }

                if *num_edges > removed {
                    *num_edges -= removed;
                } else {
                    parents_map.remove(&parent_idx);
                }
            }
        }
    }

    fn iter_parents(&self) -> impl Iterator<Item = &ObjIdx> {
        let single_opt = match &self.parents {
            Parents::Single(ref val) => Some(val),
            _ => None,
        };

        let multiple_opt = match &self.parents {
            Parents::Multiple(ref parents_map) => Some(parents_map.keys()),
            _ => None,
        };

        single_opt
            .into_iter()
            .chain(multiple_opt.into_iter().flatten())
    }

    #[inline]
    fn all_links(&self) -> impl Iterator<Item = &Link> {
        self.real_links.iter().chain(self.virtual_links.iter())
    }

    fn link_positions_valid(&self, num_objs: usize) -> bool {
        let table_size = self.table_size();
        // HarfBuzz keeps a set of the bytes assigned so far, and looks every link up in it.
        // Links mostly come in the order of their positions, and then each one only has to
        // start after the one before it. Only links that are out of order are sorted to find
        // the ones that overlap.
        // ref: <https://github.com/harfbuzz/harfbuzz/blob/3225861de73b08d656f11cf08508f95d90b918cf/src/graph/graph.hh#L193-L235>
        let mut ascending = true;
        let mut next_free = 0_u64;
        for l in &self.real_links {
            if l.obj_idx() as usize >= num_objs {
                return false;
            }

            let width = l.link_width() as u8;
            if width < 2 {
                return false;
            }

            // ref: <https://github.com/harfbuzz/harfbuzz/commit/c8e9f14fd371f0ce97d4b5a49680087e13c627a5>
            let start = l.position();
            let Some(end) = start.checked_add(u32::from(width) - 1) else {
                return false;
            };
            if end as usize >= table_size {
                return false;
            }

            ascending &= u64::from(start) >= next_free;
            next_free = u64::from(end) + 1;
        }
        if ascending {
            return true;
        }

        let mut ranges: Vec<(u32, u32)> = self
            .real_links
            .iter()
            .map(|l| (l.position(), l.position() + (l.link_width() as u32 - 1)))
            .collect();
        ranges.sort_unstable();
        ranges.windows(2).all(|w| w[0].1 < w[1].0)
    }

    fn has_max_priority(&self) -> bool {
        self.priority >= 3
    }

    fn raise_priority(&mut self) -> bool {
        if self.has_max_priority() {
            return false;
        }

        self.priority += 1;
        true
    }

    fn modified_distance(&self, order: u32) -> i64 {
        let prev_dist = self.distance as i64;
        let table_size = (self.tail - self.head) as i64;

        let distance = if self.has_max_priority() {
            0
        } else {
            // Use the full 45-bit non-negative range left above the 18-bit order field.
            // ref: <https://github.com/harfbuzz/harfbuzz/commit/4cf1474dfa5ca73c985cb246d95d8214dac4e978>
            match self.priority {
                0 => prev_dist,
                1 => prev_dist - table_size / 2,
                2 => prev_dist - table_size,
                _ => 0,
            }
            .clamp(0, i64::MAX >> 18)
        };

        (distance << 18) | (0x003FFFF & order as i64)
    }

    fn incoming_edges(&self) -> usize {
        self.incoming_edges as usize
    }

    // Total real incoming edges, including duplicate links from the same parent.
    fn real_incoming_edges(&self) -> usize {
        self.incoming_edges
            .saturating_sub(self.incoming_virtual_edges) as usize
    }

    // Return whether this vertex has more than one distinct parent (real or virtual).
    fn has_multiple_parents(&self) -> bool {
        matches!(&self.parents, Parents::Multiple(parents_map) if parents_map.len() > 1)
    }

    fn is_leaf(&self) -> bool {
        self.real_links.is_empty() && self.virtual_links.is_empty()
    }

    fn incoming_edges_from_parent(&self, parent_idx: ObjIdx) -> usize {
        match &self.parents {
            Parents::Empty => 0,
            Parents::Single(single_parent) => {
                if parent_idx == *single_parent {
                    1
                } else {
                    0
                }
            }
            Parents::Multiple(parents_map) => *parents_map.get(&parent_idx).unwrap_or(&0),
        }
    }

    fn give_max_priority(&mut self) {
        if !self.has_max_priority() {
            self.priority = 3;
        }
    }

    pub(crate) fn add_link(
        &mut self,
        width: LinkWidth,
        child_idx: ObjIdx,
        position: u32,
        is_virtual: bool,
    ) {
        let link = Link::new(width, child_idx, position);
        if is_virtual {
            self.virtual_links.push(link);
        } else {
            self.real_links.add_link(link);
        }
    }

    pub(crate) fn child_idxes(&self) -> FastHashMap<ObjIdx, u32> {
        let mut out = FastHashMap::default();
        for l in &self.real_links {
            let obj_idx = l.obj_idx();
            let pos = l.position();
            out.entry(obj_idx)
                .and_modify(|p| {
                    if *p < pos {
                        *p = pos
                    }
                })
                .or_insert(pos);
        }
        out
    }

    pub(crate) fn remap_child(
        &mut self,
        pos: u32,
        new_child_idx: ObjIdx,
    ) -> Result<(), RepackError> {
        if self.real_links.update_link_at_pos(pos, new_child_idx) {
            return Ok(());
        }
        Err(RepackError::GraphErrorInvalidLinkPosition)
    }

    fn real_links(&self) -> &RealLinks {
        &self.real_links
    }
}

#[derive(Default, Debug)]
pub(crate) struct Graph {
    vertices: Vec<Vertex>,
    // an object's id will not change
    // the ordering vector stores sorted object ordering
    ordering: Vec<ObjIdx>,
    ordering_scratch: Vec<ObjIdx>,
    num_roots_for_space: Vec<usize>,
    data: Vec<u8>,
    /// The LookupList2 of a version 1.2 GSUB or GPOS table, whose lookups
    /// rather than the whole list become packing spaces.
    wide_lookup_list: Option<ObjIdx>,
    /// Vertices visited by sort_shortest_distance() so far, checked against
    /// MAX_SORTED_VERTICES.
    sorted_vertices: usize,
    /// Links walked by sort_shortest_distance() so far, checked against MAX_SORTED_LINKS.
    sorted_links: usize,
    /// Bytes copied by duplicate_vertex() so far, checked against MAX_DUPLICATED_BYTES.
    duplicated_bytes: usize,
    /// Links walked by find_space_roots_with_nested() so far, checked against
    /// MAX_ROOT_SEARCH_LINKS.
    root_search_links: usize,
    /// Links walked by find_subgraph_size() so far, checked against MAX_SIZED_LINKS.
    sized_links: usize,

    // graph state flags
    parents_invalid: bool,
    distance_invalid: bool,
    positions_invalid: bool,
}

impl Graph {
    /// Builds a graph from a serializer, taking over its buffer and links
    /// instead of copying them.
    pub(crate) fn from_serializer(mut s: Serializer) -> Result<Self, RepackError> {
        let count = s.packed_idxs().len();
        if count > MAX_VERTICES {
            return Err(RepackError::ErrorMaxOperationsExceeded);
        }

        let mut this = Graph {
            vertices: Vec::with_capacity(count),
            ordering: Vec::with_capacity(count),
            ordering_scratch: Vec::with_capacity(count),
            data: s.take_data(),
            parents_invalid: true,
            positions_invalid: true,
            wide_lookup_list: None,
            distance_invalid: true,
            ..Default::default()
        };

        this.num_roots_for_space.push(1);
        for i in 0..count {
            let pool_idx = s.packed_idxs()[i];
            let (head, tail, real_links, virtual_links) = s
                .take_object(pool_idx)
                .ok_or(RepackError::GraphErrorInvalidObjIndex)?;
            let v = Vertex::from_object(head, tail, real_links, virtual_links);
            if !v.link_positions_valid(count) {
                return Err(RepackError::GraphErrorInvalidLinkPosition);
            }
            if v.virtual_links
                .iter()
                .any(|l| l.obj_idx() as usize >= count)
            {
                return Err(RepackError::GraphErrorInvalidObjIndex);
            }
            this.vertices.push(v);
        }

        let mut i = 0;
        this.ordering.resize_with(count, || {
            i += 1;
            to_obj_idx(count - i)
        });
        Ok(this)
    }

    pub(crate) fn vertex(&self, obj_idx: ObjIdx) -> Option<&Vertex> {
        self.vertices.get(obj_idx as usize)
    }

    fn mut_vertex(&mut self, obj_idx: ObjIdx) -> Option<&mut Vertex> {
        self.vertices.get_mut(obj_idx as usize)
    }

    /// Records the LookupList2 of a version 1.2 GSUB or GPOS table.
    pub(crate) fn set_wide_lookup_list(&mut self, obj_idx: Option<ObjIdx>) {
        self.wide_lookup_list = obj_idx;
    }

    pub(crate) fn vertex_data(&self, obj_idx: ObjIdx) -> Option<&[u8]> {
        let v = self.vertex(obj_idx)?;
        self.data.get(v.head..v.tail)
    }

    fn vertex_data_mut(&mut self, obj_idx: ObjIdx) -> Option<&mut [u8]> {
        let v = self.vertices.get_mut(obj_idx as usize)?;
        if v.shares_data {
            // copy on write, so that the other vertices with these bytes keep them as they are
            let (head, tail) = (v.head, v.tail);
            self.data.get(head..tail)?;
            v.head = self.data.len();
            self.data.extend_from_within(head..tail);
            v.tail = self.data.len();
            v.shares_data = false;
        }
        self.data.get_mut(v.head..v.tail)
    }

    // Generates a new topological sorting of graph ordered by the shortest
    // distance to each node if positions are marked as invalid.
    pub(crate) fn sort_shortest_distance_if_needed(&mut self) -> Result<(), RepackError> {
        if !self.positions_invalid {
            return Ok(());
        }
        self.sort_shortest_distance()
    }

    // Generates a new topological sorting of graph ordered by the shortest
    // distance to each node.
    pub(crate) fn sort_shortest_distance(&mut self) -> Result<(), RepackError> {
        if self.vertices.len() < 2 {
            // no need to do sorting when num of nodes < 2
            return Ok(());
        }

        self.sorted_vertices = self.sorted_vertices.saturating_add(self.vertices.len());
        let num_links: usize = self
            .vertices
            .iter()
            .map(|v| v.real_links.len() + v.virtual_links.len())
            .sum();
        self.sorted_links = self.sorted_links.saturating_add(num_links);
        if self.sorted_vertices > MAX_SORTED_VERTICES || self.sorted_links > MAX_SORTED_LINKS {
            return Err(RepackError::ErrorMaxOperationsExceeded);
        }

        self.positions_invalid = true;
        self.update_distances()?;

        let v_count = self.vertices.len();
        let mut queue = PriorityQueue::with_capacity(v_count);
        let mut removed_edges = vec![0_usize; v_count];

        self.update_parents()?;
        self.ordering_scratch.resize(v_count, 0);
        queue.push((self.root().modified_distance(0), self.root_idx() as usize));
        let mut order = 1_u32;
        let mut pos = 0;

        let new_ordering = &mut self.ordering_scratch;
        while let Some((_, next_id)) = queue.pop() {
            if pos >= v_count {
                // we're out of ids, meaning we've visited the same node more than once
                return Err(RepackError::GraphErrorCycleDetected);
            }
            new_ordering[pos] = next_id as ObjIdx;
            pos += 1;

            let next_v = &self.vertices[next_id];
            for link in next_v.all_links() {
                let child_idx = link.obj_idx() as usize;
                // ref: <https://github.com/harfbuzz/harfbuzz/commit/7eac03d53c432945c28addc2e162e405e2071e6f>
                if child_idx >= v_count {
                    return Err(RepackError::GraphErrorInvalidObjIndex);
                }
                removed_edges[child_idx] += 1;

                let child_v = &self.vertices[child_idx];
                if child_v.incoming_edges() == removed_edges[child_idx] {
                    queue.push((child_v.modified_distance(order), child_idx));
                    order += 1;
                }
            }
        }

        std::mem::swap(&mut self.ordering, new_ordering);
        if pos != v_count {
            return Err(RepackError::GraphErrorOrphanedNodes);
            //TODO: add print_orphaned_nodes()
        }
        Ok(())
    }

    fn root(&self) -> &Vertex {
        &self.vertices[self.root_idx() as usize]
    }

    pub(crate) fn update_parents(&mut self) -> Result<(), RepackError> {
        if !self.parents_invalid {
            return Ok(());
        }

        for v in self.vertices.iter_mut() {
            v.reset_parents();
        }

        for idx in 0..self.vertices.len() {
            let v = &self.vertices[idx];
            let idx = idx as ObjIdx;

            self.ordering_scratch.clear();
            for l in v.real_links() {
                self.ordering_scratch.push(l.obj_idx());
            }

            let num_real_links = v.real_links().len();
            for l in &v.virtual_links {
                self.ordering_scratch.push(l.obj_idx());
            }

            for child_idx in &self.ordering_scratch[0..num_real_links] {
                let Some(v) = self.vertices.get_mut(*child_idx as usize) else {
                    return Err(RepackError::GraphErrorInvalidObjIndex);
                };
                v.add_parent(idx, false);
            }

            for child_idx in &self.ordering_scratch[num_real_links..] {
                let Some(v) = self.vertices.get_mut(*child_idx as usize) else {
                    return Err(RepackError::GraphErrorInvalidObjIndex);
                };
                v.add_parent(idx, true);
            }
        }
        self.parents_invalid = false;
        Ok(())
    }

    // Finds the distance to each object in the graph from the root node
    // Uses Dijkstra's algorithm to find all of the shortest distances.
    // ref: <https://github.com/harfbuzz/harfbuzz/blob/3f70b6987830bba1e4922cad03028cdd9d78b3a1/src/graph/graph.hh#L1512C13-L1512C72>
    pub(crate) fn update_distances(&mut self) -> Result<(), RepackError> {
        if !self.distance_invalid {
            return Ok(());
        }

        let root_idx = self.root_idx() as usize;
        self.vertices[root_idx].distance = 0;

        let count = self.vertices.len();
        let mut queue = PriorityQueue::with_capacity(count);
        queue.push((0_u64, root_idx));

        let mut visited = vec![false; count];
        let mut distance_map = vec![u64::MAX / 2; count];
        while let Some((next_distance, next_idx)) = queue.pop() {
            if visited[next_idx] {
                continue;
            }

            let next_v = &self.vertices[next_idx];
            visited[next_idx] = true;

            for link in next_v.all_links() {
                let child_idx = link.obj_idx() as usize;
                // ref: <https://github.com/harfbuzz/harfbuzz/commit/7eac03d53c432945c28addc2e162e405e2071e6f>
                if child_idx >= count {
                    return Err(RepackError::GraphErrorInvalidObjIndex);
                }
                if visited[child_idx] {
                    continue;
                }

                let child_v = &self.vertices[child_idx];
                let link_width = if link.link_width() == LinkWidth::Zero {
                    4
                } else {
                    link.link_width() as u8
                };

                let child_weight = (child_v.tail - child_v.head) as u64
                    + (1u64 << (link_width * 8)) * (u64::from(child_v.space) + 1);
                let child_distance = next_distance + child_weight;
                if child_distance < distance_map[child_idx] {
                    distance_map[child_idx] = child_distance;
                    queue.push((child_distance, child_idx));
                }
            }
        }

        // to avoid multiple references issue, update distances from the map
        for (distance, v) in distance_map.iter().zip(self.vertices.iter_mut()) {
            v.distance = *distance;
        }

        if !queue.is_empty() {
            return Err(RepackError::GraphErrorOrphanedNodes);
        }

        self.distance_invalid = false;
        Ok(())
    }

    pub(crate) fn root_idx(&self) -> ObjIdx {
        self.ordering[0]
    }

    pub(crate) fn is_fully_connected(&mut self) -> Result<(), RepackError> {
        self.update_parents()?;

        // Root cannot have parents
        if self.root().incoming_edges() > 0 {
            return Err(RepackError::GraphErrorInvalidRoot);
        }

        let root_idx = self.root_idx();
        if self
            .vertices
            .iter()
            .take(root_idx as usize)
            .any(|v| v.incoming_edges() == 0)
        {
            return Err(RepackError::GraphErrorOrphanedNodes);
        }
        Ok(())
    }

    fn total_size_in_bytes(&self) -> usize {
        self.vertices
            .iter()
            .map(|v| v.tail - v.head)
            .reduce(|acc, e| acc + e)
            .unwrap_or(0)
    }

    pub(crate) fn serialize(&self) -> Result<Vec<u8>, SerializeErrorFlags> {
        let mut s = Serializer::new(self.total_size_in_bytes())?;
        s.reserve_objects(self.ordering.len());
        s.start_serialize()?;

        let vertices = &self.vertices;
        let data = &self.data;
        // ref: <https://github.com/harfbuzz/harfbuzz/blob/07ee609f5abe59b591e4a6cf99db890be556501b/src/graph/serialize.hh#L245>
        let mut id_map = vec![0; self.ordering.len()];
        for i in self.ordering.iter().rev() {
            let i = *i as usize;
            let v = &vertices[i];

            let obj_bytes = &data[v.head..v.tail];
            let obj_size = obj_bytes.len();
            s.push()?;
            let start = s.embed_bytes(obj_bytes)?;

            for link in v.real_links() {
                let link_pos = link.position();
                serialize_link(&mut s, link, link_pos as usize, start, obj_size, &id_map)?;
            }

            let new_idx = s
                .pop_pack(false)
                .ok_or(SerializeErrorFlags::SERIALIZE_ERROR_OTHER)?;
            id_map[i] = new_idx;
        }
        s.end_serialize();

        if s.in_error() {
            return Err(s.error());
        }

        Ok(s.copy_bytes())
    }

    // compute the serialized start/end positions for each vertex
    fn update_positions(&mut self) {
        if !self.positions_invalid {
            return;
        }

        // Positions are stored as u32. A table that doesn't fit in 4GB can't be stored in a
        // font, so saturate: offset_overflows() reports any link involving a saturated position
        // as overflowing.
        let to_pos = |pos: usize| u32::try_from(pos).unwrap_or(u32::MAX);
        let mut cur_pos = 0;
        let vertices = &mut self.vertices;
        for i in &self.ordering {
            let v = &mut vertices[*i as usize];
            v.start = to_pos(cur_pos);
            cur_pos += v.tail - v.head;
            v.end = to_pos(cur_pos);
        }

        self.positions_invalid = false;
    }

    #[inline]
    fn offset_overflows(&self, parent_v: &Vertex, link: &Link) -> bool {
        let vertices = &self.vertices;
        let child_v = &vertices[link.obj_idx() as usize];
        if [child_v.start, parent_v.start, parent_v.end].contains(&u32::MAX) {
            return link.link_width() != LinkWidth::Zero;
        }
        let mut offset = match link.whence() {
            OffsetWhence::Head => child_v.start - parent_v.start,
            OffsetWhence::Tail => child_v.start - parent_v.end,
            OffsetWhence::Absolute => child_v.start,
        } as usize;

        let bias = link.bias() as usize;
        assert!(offset >= bias);
        offset -= bias;

        //TODO: support signed offset?
        match link.link_width() {
            LinkWidth::Two => offset > u16::MAX as usize,
            LinkWidth::Three => offset > (Uint24::MAX).to_u32() as usize,
            LinkWidth::Four => offset > u32::MAX as usize,
            LinkWidth::Zero => false,
        }
    }

    pub(crate) fn has_overflows(&mut self) -> bool {
        self.update_positions();
        let vertices = &self.vertices;
        for parent_idx in &self.ordering {
            let parent_v = &vertices[*parent_idx as usize];
            for link in parent_v.real_links() {
                if self.offset_overflows(parent_v, link) {
                    return true;
                }
            }
        }
        false
    }

    pub(crate) fn overflows(&mut self) -> Vec<Overflow> {
        self.update_positions();
        let vertices = &self.vertices;
        let mut overflows = FastHashMap::default();
        let mut out = Vec::new();
        for parent_idx in &self.ordering {
            let parent_v = &vertices[*parent_idx as usize];
            for link in parent_v.real_links() {
                if !self.offset_overflows(parent_v, link) {
                    continue;
                }

                let overflow = ((*parent_idx as u64) << 32) | (link.obj_idx() as u64);
                if overflows.insert(overflow, 1).is_some() {
                    continue;
                }
                out.push(Overflow(overflow));
            }
        }
        out
    }

    pub(crate) fn assign_spaces(&mut self) -> Result<bool, RepackError> {
        self.update_parents()?;
        // Extension promotion changes the graph; discard earlier packing attempts.
        for vertex in &mut self.vertices {
            vertex.space = 0;
            vertex.priority = 0;
        }
        self.num_roots_for_space.clear();
        self.num_roots_for_space.push(1);
        self.distance_invalid = true;
        self.positions_invalid = true;
        let (mut roots, mut visited) = self.find_space_roots()?;
        if roots.is_empty() {
            return Ok(false);
        }

        visited.invert();
        let mut visited_subgraph_nodes = IntSet::empty();
        // Collect the wide links into the roots once rather than walking all links of their
        // parents again for every space. Spaces don't share nodes, so isolating one doesn't
        // change the links into the roots of the others.
        let wide_links = self.wide_links(&roots);
        loop {
            let Some(next) = roots.first() else {
                break;
            };
            let mut connected_roots = IntSet::empty();
            self.find_connected_nodes(next, &mut roots, &mut visited, &mut connected_roots)?;

            self.isolate_subgraph(
                &mut connected_roots,
                &mut visited_subgraph_nodes,
                &wide_links,
            )?;
            let next_space = self.next_space();
            if next_space >= MAX_SPACES {
                return Err(RepackError::ErrorMaxOperationsExceeded);
            }

            self.num_roots_for_space
                .push(connected_roots.len() as usize);
            self.distance_invalid = true;
            self.positions_invalid = true;

            let vertices = &mut self.vertices;
            for obj_idx in connected_roots.iter() {
                vertices[obj_idx as usize].space = next_space as u32;
            }
        }
        Ok(true)
    }

    // Finds all nodes in targets that are reachable from start_idx, nodes in visited will be skipped.
    // For this search the graph is treated as being undirected.
    // Connected targets will be added to connected and removed from targets. All visited nodes will be added to visited.
    fn find_connected_nodes(
        &mut self,
        start_idx: ObjIdx,
        targets: &mut IntSet<u32>,
        visited: &mut IntSet<u32>,
        connected: &mut IntSet<u32>,
    ) -> Result<(), RepackError> {
        if start_idx as usize >= self.vertices.len() {
            return Err(RepackError::GraphErrorInvalidObjIndex);
        }
        if !visited.insert(start_idx) {
            return Ok(());
        }

        if targets.remove(start_idx) {
            connected.insert(start_idx);
        }

        if self.vertices.is_empty() {
            return Ok(());
        }
        self.ordering_scratch.resize(self.vertices.len(), 0);
        let stack = &mut self.ordering_scratch;
        stack[0] = start_idx;
        let mut stack_len = 1_usize;

        while stack_len > 0 {
            stack_len -= 1;
            let node_idx = stack[stack_len];
            let v = self
                .vertices
                .get(node_idx as usize)
                .ok_or(RepackError::GraphErrorInvalidObjIndex)?;

            // Graph is treated as undirected so search children and parents of node_idx
            for l in v.all_links() {
                let child_idx = l.obj_idx();
                if !visited.insert(child_idx) {
                    continue;
                }
                if targets.remove(child_idx) {
                    connected.insert(child_idx);
                }

                let idx = stack
                    .get_mut(stack_len)
                    .ok_or(RepackError::GraphErrorInvalidObjIndex)?;
                *idx = child_idx;
                stack_len += 1;
            }

            for p in v.iter_parents() {
                let parent_idx = *p;
                if !visited.insert(parent_idx) {
                    continue;
                }
                if targets.remove(parent_idx) {
                    connected.insert(parent_idx);
                }

                let idx = stack
                    .get_mut(stack_len)
                    .ok_or(RepackError::GraphErrorInvalidObjIndex)?;
                *idx = parent_idx;
                stack_len += 1;
            }
        }
        Ok(())
    }

    fn find_space_roots(&mut self) -> Result<(IntSet<u32>, IntSet<u32>), RepackError> {
        let (roots, visited) = self.find_space_roots_with_nested(true)?;
        if roots.len() < MAX_SPACES as u64 {
            return Ok((roots, visited));
        }
        // Keep the coarser outer 32-bit spaces if refinement exceeds the budget.
        self.find_space_roots_with_nested(false)
    }

    fn find_space_roots_with_nested(
        &mut self,
        prefer_inner: bool,
    ) -> Result<(IntSet<u32>, IntSet<u32>), RepackError> {
        let root_idx = self.root_idx();
        let mut visited = IntSet::empty();
        let mut roots = IntSet::empty();
        let vertices = &self.vertices;
        let mut queue = vec![0; vertices.len()];
        // Children of nested links that were already searched for 32-bit roots.
        let mut searched = IntSet::empty();
        for i in &self.ordering {
            if visited.contains(*i) {
                continue;
            }
            let Some(v) = vertices.get(*i as usize) else {
                return Err(RepackError::GraphErrorInvalidObjIndex);
            };
            for l in v.real_links() {
                if l.is_signed() {
                    continue;
                }

                // As in HarfBuzz, a 24-bit link's subgraph splits at its
                // 32-bit links; so does a wide lookup list, whose lookups
                // need their own spaces. Other 32-bit links are roots.
                if l.link_width() == LinkWidth::Three && *i == root_idx {
                    continue;
                }
                let nested = match l.link_width() {
                    LinkWidth::Three => true,
                    LinkWidth::Four => prefer_inner && self.wide_lookup_list == Some(l.obj_idx()),
                    _ => false,
                };
                match l.link_width() {
                    LinkWidth::Three | LinkWidth::Four if nested => {
                        let obj_idx = l.obj_idx();
                        // Many links can lead to one child; searching it again would find
                        // the same roots, which are already recorded.
                        if !searched.insert(obj_idx) {
                            continue;
                        }
                        let mut sub_roots = IntSet::empty();
                        Self::find_32bit_roots(
                            vertices,
                            obj_idx,
                            &mut sub_roots,
                            &mut queue,
                            &mut self.root_search_links,
                        )?;
                        if sub_roots.is_empty() {
                            roots.insert(obj_idx);
                            self.find_subgraph_nodes(obj_idx, &mut visited, &mut queue)?;
                        } else {
                            for idx in sub_roots.iter() {
                                roots.insert(idx);
                                self.find_subgraph_nodes(idx, &mut visited, &mut queue)?;
                            }
                        }
                    }
                    LinkWidth::Four => {
                        let obj_idx = l.obj_idx();
                        roots.insert(obj_idx);
                        self.find_subgraph_nodes(obj_idx, &mut visited, &mut queue)?;
                    }
                    _ => continue,
                }
            }
        }
        Ok((roots, visited))
    }

    #[inline]
    fn find_subgraph_nodes(
        &self,
        obj_idx: ObjIdx,
        subgraph: &mut IntSet<u32>,
        queue: &mut Vec<ObjIdx>,
    ) -> Result<(), RepackError> {
        traverse_directed_bfs(
            queue,
            &self.vertices,
            obj_idx,
            false,
            |_parent, _link, child, _depth| Ok(subgraph.insert(child)),
        )
    }

    fn find_subgraph_nodes_incoming_edges(
        &mut self,
        start_idx: ObjIdx,
        subgraph_map: &mut FastHashMap<u32, usize>,
    ) -> Result<(), RepackError> {
        traverse_directed_bfs(
            &mut self.ordering_scratch,
            &self.vertices,
            start_idx,
            false,
            |_parent, _link, child, depth| {
                if depth == 0 {
                    return Ok(true);
                }
                let mut is_new = false;
                subgraph_map
                    .entry(child)
                    .and_modify(|c| *c += 1)
                    .or_insert_with(|| {
                        is_new = true;
                        1
                    });
                Ok(is_new)
            },
        )
    }

    // Sums the sizes of the nodes reachable from obj_idx through real links which are not in
    // visited yet, and adds them to visited.
    //
    // Virtual links are not followed: they only constrain the order of two objects, and on a
    // shared object they lead to nodes that belong to its other users.
    pub(crate) fn find_subgraph_size(
        &mut self,
        obj_idx: ObjIdx,
        visited: &mut IntSet<u32>,
        queue: &mut Vec<ObjIdx>,
        max_depth: u16,
    ) -> Result<usize, RepackError> {
        let mut size = 0;
        let vertices = &self.vertices;
        let sized_links = &mut self.sized_links;
        traverse_directed_bfs(
            queue,
            vertices,
            obj_idx,
            true,
            |_parent, _link, child, depth| {
                if *sized_links >= MAX_SIZED_LINKS {
                    return Err(RepackError::ErrorMaxOperationsExceeded);
                }
                *sized_links += 1;
                if !visited.insert(child) {
                    return Ok(false);
                }

                size += vertices[child as usize].table_size();
                Ok(depth < max_depth as usize)
            },
        )?;
        Ok(size)
    }

    // Finds the topmost children of 32bit offsets in the subgraph starting at obj_idx.
    // Adds the number of links walked to `walked_links`, aborting immediately if
    // `MAX_ROOT_SEARCH_LINKS` would be exceeded.
    fn find_32bit_roots(
        vertices: &[Vertex],
        obj_idx: ObjIdx,
        roots: &mut IntSet<u32>,
        queue: &mut Vec<ObjIdx>,
        walked_links: &mut usize,
    ) -> Result<(), RepackError> {
        // Note: this specifically requires a BFS based traversal to ensure we don't recurse through
        // a node that is accessible via both 32bit and non-32 bit links.
        //
        // Only real links can form 32 bit spaces, so virtual links are not traversed. This is
        // called for every wide link: walking the virtual links of shared objects each time is
        // quadratic.
        let mut visited = IntSet::empty();
        traverse_directed_bfs(queue, vertices, obj_idx, true, |parent, link, child, _| {
            if *walked_links >= MAX_ROOT_SEARCH_LINKS {
                return Err(RepackError::ErrorMaxOperationsExceeded);
            }
            *walked_links += 1;
            if let (Some(parent), Some(_link)) = (parent, link) {
                if roots.contains(parent) {
                    // Don't traverse from something that's already marked as a root.
                    return Ok(false);
                }
            }

            if let Some(link) = link {
                if !link.is_signed() && link.link_width() == LinkWidth::Four {
                    roots.insert(child);
                    visited.insert(child);
                    return Ok(false);
                }
            }
            Ok(visited.insert(child))
        })
    }

    // Isolates the subgraph of nodes reachable from root. Any links to nodes in the subgraph
    // that originate from outside of the subgraph will be removed by duplicating the linked to
    // object
    // Indices stored in roots will be updated if any of the roots are duplicated to new indices.
    // wide_links holds the result of wide_links() for a set of vertices that includes roots.
    fn isolate_subgraph(
        &mut self,
        roots: &mut IntSet<u32>,
        visited: &mut IntSet<u32>,
        wide_links: &WideLinks,
    ) -> Result<bool, RepackError> {
        self.update_parents()?;

        // The parents with 24 or 32 bit wide links into roots.
        let mut parents = IntSet::empty();
        let mut subgraph_map = FastHashMap::default();
        // Seed every root, with the number of its wide incoming links, before traversal can
        // count edges into another root.
        for root_idx in roots.iter() {
            let links = wide_links.get(&root_idx).map_or(&[][..], Vec::as_slice);
            parents.extend_unsorted(links.iter().map(|(parent_idx, _)| *parent_idx));
            subgraph_map.insert(root_idx, links.len());
        }
        for root_idx in roots.iter() {
            self.find_subgraph_nodes_incoming_edges(root_idx, &mut subgraph_map)?;
        }

        let len = self.vertices.len();
        let mut index_map = FastHashMap::default();
        for (idx, num_incoming_edges) in subgraph_map.iter() {
            let obj_idx = *idx;
            assert!((obj_idx as usize) < len);
            // duplicate objects with incoming links from outside the subgraph.
            if *num_incoming_edges < self.vertices[obj_idx as usize].incoming_edges() {
                self.duplicate_subgraph(obj_idx, &mut index_map, visited)?;
            }
        }

        if index_map.is_empty() {
            return Ok(false);
        }

        let new_subgraph = subgraph_map
            .keys()
            .map(|idx| index_map.get(idx).copied().unwrap_or(*idx))
            .collect();

        self.remap_obj_indices(&index_map, new_subgraph)?;
        self.remap_wide_links(&index_map, &parents, wide_links)?;

        for (old, new) in index_map.iter() {
            if roots.remove(*old) {
                roots.insert(*new);
            }
        }
        Ok(true)
    }

    fn remap_obj_indices(
        &mut self,
        index_map: &FastHashMap<ObjIdx, ObjIdx>,
        it: IntSet<u32>,
    ) -> Result<(), RepackError> {
        let mut old_to_new_idx_parents = Vec::new();
        for parent_idx in it.iter() {
            let Some(obj) = self.vertices.get_mut(parent_idx as usize) else {
                return Err(RepackError::GraphErrorInvalidObjIndex);
            };
            for l in obj.real_links.iter_mut() {
                let old_idx = l.obj_idx();
                let Some(new_idx) = index_map.get(&old_idx) else {
                    continue;
                };
                l.update_obj_idx(*new_idx);
                old_to_new_idx_parents.push((old_idx, *new_idx, parent_idx, false));
            }

            for l in &mut obj.virtual_links {
                let old_idx = l.obj_idx();
                let Some(new_idx) = index_map.get(&old_idx) else {
                    continue;
                };
                l.update_obj_idx(*new_idx);
                old_to_new_idx_parents.push((old_idx, *new_idx, parent_idx, true));
            }
        }
        self.reassign_parents(&old_to_new_idx_parents)
    }

    // Like remap_obj_indices() for the 24 or 32 bit wide links of parents, but only visits the
    // links in wide_links that lead to a remapped vertex instead of all links of the parents.
    fn remap_wide_links(
        &mut self,
        index_map: &FastHashMap<ObjIdx, ObjIdx>,
        parents: &IntSet<u32>,
        wide_links: &WideLinks,
    ) -> Result<(), RepackError> {
        // At most this many vertices are both remapped and linked to. Most have one wide link
        // from the parents, so this is usually the number of links to remap.
        let mut to_remap = Vec::with_capacity(wide_links.len().min(index_map.len()));
        for (old_idx, new_idx) in index_map.iter() {
            let Some(links) = wide_links.get(old_idx) else {
                continue;
            };
            for (parent_idx, link_idx) in links {
                if parents.contains(*parent_idx) {
                    to_remap.push((*parent_idx, *link_idx, *old_idx, *new_idx));
                }
            }
        }
        // in the order a scan of the parents' links would remap them
        to_remap.sort_unstable();

        let mut old_to_new_idx_parents = Vec::with_capacity(to_remap.len());
        for (parent_idx, link_idx, old_idx, new_idx) in to_remap {
            let Some(l) = self
                .vertices
                .get_mut(parent_idx as usize)
                .and_then(|v| v.real_links.get_mut(link_idx))
            else {
                return Err(RepackError::GraphErrorInvalidObjIndex);
            };
            // A parent that is also in the subgraph has been remapped already.
            if l.obj_idx() != old_idx {
                continue;
            }
            // wide_links() recorded a wide link at this index, and links are only retargeted in
            // place. Should that ever stop holding, don't move a narrow link into another space.
            let is_wide = is_wide_link(l);
            debug_assert!(
                is_wide,
                "link {link_idx} of vertex {parent_idx} is no longer wide"
            );
            if !is_wide {
                continue;
            }
            l.update_obj_idx(new_idx);
            old_to_new_idx_parents.push((old_idx, new_idx, parent_idx, false));
        }
        self.reassign_parents(&old_to_new_idx_parents)
    }

    // Also Corrects the parents map on the previous and new child nodes.
    fn reassign_parents(
        &mut self,
        old_to_new_idx_parents: &[(ObjIdx, ObjIdx, ObjIdx, bool)],
    ) -> Result<(), RepackError> {
        let vertices = &mut self.vertices;
        for (old_idx, new_idx, parent_idx, is_virtual) in old_to_new_idx_parents {
            let Some(old_v) = vertices.get_mut(*old_idx as usize) else {
                return Err(RepackError::GraphErrorInvalidObjIndex);
            };
            old_v.remove_parent(*parent_idx, 1, *is_virtual);

            let Some(new_v) = vertices.get_mut(*new_idx as usize) else {
                return Err(RepackError::GraphErrorInvalidObjIndex);
            };
            new_v.add_parent(*parent_idx, *is_virtual);
        }
        Ok(())
    }

    // duplicates all nodes in the subgraph reachable from start_idx. Does not re-assign
    // links. index_map is updated with mappings from old idx to new idx.
    // If a duplication has already been performed for a given index, then it will be skipped.
    fn duplicate_subgraph(
        &mut self,
        start_idx: ObjIdx,
        index_map: &mut FastHashMap<ObjIdx, ObjIdx>,
        visited: &mut IntSet<u32>,
    ) -> Result<(), RepackError> {
        if index_map.contains_key(&start_idx) {
            return Ok(());
        }

        let mut to_duplicate = Vec::new();
        visited.clear();

        traverse_directed_bfs(
            &mut self.ordering_scratch,
            &self.vertices,
            start_idx,
            false,
            |_parent, _link, child, _depth| {
                if index_map.contains_key(&child) || !visited.insert(child) {
                    return Ok(false);
                }
                to_duplicate.push(child);
                Ok(true)
            },
        )?;

        for node_idx in to_duplicate {
            let clone_idx = self.duplicate_vertex(node_idx, false)?;
            index_map.insert(node_idx, clone_idx);
        }
        Ok(())
    }

    // Makes room for one more vertex. Vertices are only added a few at a time (duplication and
    // splitting), so grow by 1.5x like HarfBuzz's vectors instead of letting Vec double, which
    // would reserve space for as many vertices again as the graph started with.
    fn reserve_vertex(&mut self) {
        let len = self.vertices.len();
        if len == self.vertices.capacity() {
            self.vertices.reserve_exact(len / 2 + 8);
        }
    }

    /// Creates a copy of the specified vertex and returns the new vertex idx.
    fn duplicate_vertex(
        &mut self,
        obj_idx: ObjIdx,
        copy_data: bool,
    ) -> Result<ObjIdx, RepackError> {
        if self.vertices.len() >= MAX_VERTICES {
            return Err(RepackError::ErrorMaxOperationsExceeded);
        }
        let v = self
            .vertex(obj_idx)
            .ok_or(RepackError::GraphErrorInvalidObjIndex)?;
        // The table data counts even when it isn't copied here: the copy is serialized as a
        // table of its own.
        let table_size = v.table_size();
        let num_links = v.real_links.len() + v.virtual_links.len();
        let copy_size =
            table_size.saturating_add(num_links.saturating_mul(std::mem::size_of::<Link>()));
        self.duplicated_bytes = self.duplicated_bytes.saturating_add(copy_size);
        if self.duplicated_bytes > MAX_DUPLICATED_BYTES {
            return Err(RepackError::ErrorMaxOperationsExceeded);
        }

        let clone_idx = to_obj_idx(self.vertices.len());
        self.positions_invalid = true;
        self.distance_invalid = true;

        self.reserve_vertex();
        self.ordering.push(clone_idx);

        let v = &self.vertices[obj_idx as usize];
        let mut new_v = Vertex::duplicate(v);
        if copy_data && table_size > 0 {
            new_v.head = self.data.len();
            self.data.extend_from_within(v.head..v.tail);
            new_v.tail = self.data.len();
        } else if table_size > 0 {
            // Both now use the same bytes, as in HarfBuzz. Subtable splitting edits vertex data
            // in place, and can run after a failed packing attempt has duplicated vertices, so
            // whichever of the two is edited first takes a copy (see vertex_data_mut).
            // ref: <https://github.com/harfbuzz/harfbuzz/blob/3225861de73b08d656f11cf08508f95d90b918cf/src/graph/graph.hh#L1378-L1421>
            new_v.shares_data = true;
            self.vertices[obj_idx as usize].shares_data = true;
        }
        let vertices = &mut self.vertices;

        for l in new_v.real_links() {
            vertices
                .get_mut(l.obj_idx() as usize)
                .ok_or(RepackError::GraphErrorInvalidObjIndex)?
                .add_parent(clone_idx, false);
        }

        for l in &new_v.virtual_links {
            vertices
                .get_mut(l.obj_idx() as usize)
                .ok_or(RepackError::GraphErrorInvalidObjIndex)?
                .add_parent(clone_idx, true);
        }

        vertices.push(new_v);
        Ok(clone_idx)
    }

    // Returns the 24 or 32 bit wide links of all parents of the vertices in objs, keyed by the
    // vertex they link to. The links of each parent are visited once, however many of the
    // vertices it links to.
    fn wide_links(&self, objs: &IntSet<u32>) -> WideLinks {
        let vertices = &self.vertices;
        let mut parents = IntSet::empty();
        for obj_idx in objs.iter() {
            parents.extend_unsorted(vertices[obj_idx as usize].iter_parents().copied());
        }

        // The vertices in objs are space roots, which are reached through wide links, so expect
        // at least one key for each of them.
        let mut wide_links = WideLinks::with_capacity_and_hasher(
            objs.len() as usize,
            foldhash::fast::FixedState::default(),
        );
        for parent_idx in parents.iter() {
            for (link_idx, l) in vertices[parent_idx as usize]
                .real_links()
                .iter()
                .enumerate()
            {
                if is_wide_link(l) {
                    wide_links
                        .entry(l.obj_idx())
                        .or_default()
                        .push((parent_idx, link_idx));
                }
            }
        }
        wide_links
    }

    fn next_space(&self) -> usize {
        self.num_roots_for_space.len()
    }

    pub(crate) fn try_isolating_subgraphs(
        &mut self,
        overflows: &[Overflow],
    ) -> Result<bool, RepackError> {
        let mut space = 0;
        let mut roots_to_isolate = IntSet::empty();
        for overflow in overflows.iter().rev() {
            let (overflow_space, root) = self.find_root_and_space(overflow.parent())?;
            if overflow_space == 0 || self.num_roots_for_space[overflow_space] < 2 {
                continue;
            }

            if space == 0 {
                space = overflow_space;
            }

            if space == overflow_space {
                roots_to_isolate.insert(root);
            }
        }

        if roots_to_isolate.is_empty() {
            return Ok(false);
        }

        let max_to_move = self.num_roots_for_space[space] / 2;
        if roots_to_isolate.len() as usize > max_to_move {
            let mut extra = roots_to_isolate.len() as usize - max_to_move;
            for idx in &self.ordering {
                if extra == 0 {
                    break;
                }
                if roots_to_isolate.remove(*idx) {
                    extra -= 1;
                }
            }
        }

        // An overflow root still needs a new packing space when no duplication is
        // needed, so move already-isolated roots as well.
        // ref: <https://github.com/harfbuzz/harfbuzz/commit/22248564c1eb107ba51dced50cc4d8b904e02808>
        let wide_links = self.wide_links(&roots_to_isolate);
        self.isolate_subgraph(&mut roots_to_isolate, &mut IntSet::empty(), &wide_links)?;
        self.move_to_new_space(&roots_to_isolate, space)?;
        Ok(true)
    }

    fn find_root_and_space(&self, mut obj_idx: ObjIdx) -> Result<(usize, ObjIdx), RepackError> {
        // Bound the walk to vertices.len() + 1 visits so cycles fail instead of looping forever
        // while an out-of-bounds parent on the last step still reports GraphErrorInvalidObjIndex.
        // ref: <https://github.com/harfbuzz/harfbuzz/commit/91c449a64a6924afd2aee4d3eb0b80c8c7d9ad07>
        for _ in 0..=self.vertices.len() {
            let Some(v) = self.vertices.get(obj_idx as usize) else {
                return Err(RepackError::GraphErrorInvalidObjIndex);
            };
            if v.space > 0 {
                return Ok((v.space as usize, obj_idx));
            }

            let Some(&parent_idx) = v.iter_parents().next() else {
                return Ok((0, obj_idx));
            };
            obj_idx = parent_idx;
        }
        Err(RepackError::GraphErrorCycleDetected)
    }

    fn move_to_new_space(
        &mut self,
        indices: &IntSet<u32>,
        old_space: usize,
    ) -> Result<(), RepackError> {
        let new_space = self.num_roots_for_space.len();
        if new_space >= MAX_SPACES {
            return Err(RepackError::ErrorMaxOperationsExceeded);
        }
        let vertices = &mut self.vertices;
        for idx in indices.iter() {
            vertices[idx as usize].space = new_space as u32;
        }

        let num_indices = indices.len() as usize;
        self.num_roots_for_space[old_space] -= num_indices;
        self.num_roots_for_space.push(num_indices);
        self.distance_invalid = true;
        self.positions_invalid = true;
        Ok(())
    }

    fn raise_childrens_priority(&mut self, parent_idx: ObjIdx) -> bool {
        let parent_v = &self.vertices[parent_idx as usize];
        let children: Vec<ObjIdx> = parent_v
            .real_links
            .iter()
            .chain(parent_v.virtual_links.iter())
            .map(|l| l.obj_idx())
            .collect();

        let mut made_changes = false;
        for obj_idx in children {
            made_changes |= self.vertices[obj_idx as usize].raise_priority();
        }
        made_changes
    }

    // Creates a copy of child and re-assigns the link from parents to the clone.
    // The copy is a shallow copy, objects linked from child are not duplicated.
    // Returns the index of the newly created duplicate.
    // If the child_idx only has incoming edges from parents, duplication isn't possible and this will return None
    fn duplicate_and_reassign_parents(
        &mut self,
        parents: &IntSet<u32>,
        child_idx: ObjIdx,
    ) -> Result<Option<ObjIdx>, RepackError> {
        if parents.is_empty() {
            return Ok(None);
        }

        self.update_parents()?;
        let child_v = &self.vertices[child_idx as usize];
        if child_v.incoming_virtual_edges > 0 {
            return Ok(None);
        }

        let links_to_child = parents
            .iter()
            .map(|idx| child_v.incoming_edges_from_parent(idx))
            .reduce(|acc, e| acc + e)
            .unwrap_or(0);
        if links_to_child >= child_v.incoming_edges() {
            return Ok(None);
        }

        let clone_idx = self.duplicate_vertex(child_idx, false)?;
        let mut old_to_new_idx_parents = Vec::new();
        for parent_idx in parents.iter() {
            for l in self.vertices[parent_idx as usize].real_links.iter_mut() {
                if l.obj_idx() != child_idx {
                    continue;
                }
                l.update_obj_idx(clone_idx);
                old_to_new_idx_parents.push((child_idx, clone_idx, parent_idx, false));
            }

            for l in self.vertices[parent_idx as usize].virtual_links.iter_mut() {
                if l.obj_idx() != child_idx {
                    continue;
                }
                l.update_obj_idx(clone_idx);
                old_to_new_idx_parents.push((child_idx, clone_idx, parent_idx, true));
            }
        }
        self.reassign_parents(&old_to_new_idx_parents)?;
        Ok(Some(clone_idx))
    }

    fn resolve_shared_overflow(
        &mut self,
        child_idx: ObjIdx,
        mut parents: IntSet<u32>,
    ) -> Result<bool, RepackError> {
        // parents holds all of the parents in overflowing links that link to child_idx.
        // try duplicating the child node and re-assigning all of these parents to the duplicate.
        let Some(ret) = (match self.duplicate_and_reassign_parents(&parents, child_idx)? {
            None => {
                if parents.len() > 2 {
                    parents.remove(parents.first().unwrap());
                    self.duplicate_and_reassign_parents(&parents, child_idx)?
                } else {
                    None
                }
            }
            Some(clone_idx) => Some(clone_idx),
        }) else {
            return Ok(false);
        };

        if parents.len() > 1 {
            self.vertices[ret as usize].give_max_priority();
        }
        Ok(true)
    }

    // ref:<https://github.com/harfbuzz/harfbuzz/blob/8f2ecfb10303d9970c79f27fc8af0a8f686302f6/src/hb-repacker.hh#L296>
    pub(crate) fn process_overflows(
        &mut self,
        overflows: &[Overflow],
    ) -> Result<bool, RepackError> {
        let mut priority_bumped_parents = IntSet::empty();
        let mut resolution_attempted = false;
        // As in HarfBuzz, a shared overflow is resolved with the parents of the overflows up to
        // and including it that link to the same child.
        // ref: <https://github.com/harfbuzz/harfbuzz/blob/879be16fd/src/hb-repacker.hh#L246>
        // Rather than rescanning the overflow list for each overflow, count the overflowing links
        // per parent of each shared child once, and drop each overflow from the counts as the
        // loop below passes it. Children with incoming virtual edges are never duplicated.
        let mut shared_overflows: FastHashMap<ObjIdx, SharedOverflow> = FastHashMap::default();
        for overflow in overflows {
            let child_v = &self.vertices[overflow.child() as usize];
            if child_v.incoming_virtual_edges == 0 && child_v.has_multiple_parents() {
                *shared_overflows
                    .entry(overflow.child())
                    .or_default()
                    .parents
                    .entry(overflow.parent())
                    .or_default() += 1;
            }
        }

        // try resolving the furthest overflows first
        for overflow in overflows.iter().rev() {
            let child_idx = overflow.child();
            let parent_idx = overflow.parent();
            if let Some(shared) = shared_overflows.get_mut(&child_idx) {
                // A refused duplication leaves the graph's links unchanged, so it would be
                // refused again for the same parents. The parent sets only shrink as the loop
                // goes on, so they are the same exactly when they have the same size.
                let num_parents = shared.parents.len();
                if shared.refused_num_parents != Some(num_parents) {
                    let parents = shared.parents.keys().copied().collect();
                    if self.resolve_shared_overflow(child_idx, parents)? {
                        return Ok(true);
                    }
                    shared.refused_num_parents = Some(num_parents);
                }
                if let Some(count) = shared.parents.get_mut(&parent_idx) {
                    *count -= 1;
                    if *count == 0 {
                        shared.parents.remove(&parent_idx);
                    }
                }
            }

            // Priorities only go up, so once raising the priority of a parent's children has
            // been tried, trying it again for another of its overflows cannot change anything.
            if self.vertices[child_idx as usize].is_leaf()
                && priority_bumped_parents.insert(parent_idx)
                && self.raise_childrens_priority(parent_idx)
            {
                resolution_attempted = true;
            }
        }
        Ok(resolution_attempted)
    }

    //  Adds a new vertex to the graph, not connected to anything.
    fn new_vertex(&mut self, size: usize) -> Result<ObjIdx, RepackError> {
        if self.vertices.len() >= MAX_VERTICES {
            return Err(RepackError::ErrorMaxOperationsExceeded);
        }
        let new_idx = to_obj_idx(self.vertices.len());

        self.positions_invalid = true;
        self.distance_invalid = true;

        let cur_len = self.data.len();
        if size > 0 {
            self.data.resize(cur_len + size, 0);
        }

        let new_vertex = Vertex {
            head: cur_len,
            tail: cur_len + size,
            distance: 0,
            space: 0,
            ..Default::default()
        };

        self.reserve_vertex();
        self.vertices.push(new_vertex);
        self.ordering.push(new_idx);

        Ok(new_idx)
    }

    // Finds the object idx of the object pointed to by the offset at specified 'position'
    // within vertices[idx]. Sorts the links first, so that this and later lookups are binary
    // searches rather than scans of the whole list.
    #[inline]
    pub(crate) fn index_for_position(&mut self, idx: ObjIdx, position: u32) -> Option<ObjIdx> {
        let links = &mut self.vertices.get_mut(idx as usize)?.real_links;
        links.sort_if_needed();
        links.link_index_at_position(position)
    }

    fn add_parent_child_link(
        &mut self,
        parent_idx: ObjIdx,
        child_idx: ObjIdx,
        width: LinkWidth,
        position: u32,
        is_virtual: bool,
    ) -> Result<(), RepackError> {
        // Check both endpoints up front so an invalid child does not leave a dangling link.
        // ref: <https://github.com/harfbuzz/harfbuzz/commit/7eac03d53c432945c28addc2e162e405e2071e6f>
        let count = self.vertices.len();
        if parent_idx as usize >= count || child_idx as usize >= count {
            return Err(RepackError::GraphErrorInvalidObjIndex);
        }
        self.vertices[parent_idx as usize].add_link(width, child_idx, position, is_virtual);
        self.vertices[child_idx as usize].add_parent(parent_idx, is_virtual);
        Ok(())
    }

    // Moves each outgoing link of old parent whose position `target` maps to
    // `Some((new_parent_idx, new_pos))` to that parent at `new_pos`, as a `link_width` bytes wide
    // link, in a single pass over the old parent's links. Links moved to each new parent are added
    // in ascending order of `new_pos`.
    fn distribute_children(
        &mut self,
        old_parent_idx: ObjIdx,
        link_width: usize,
        target: impl FnMut(u32) -> Option<(ObjIdx, u32)>,
    ) -> Result<(), RepackError> {
        self.distance_invalid = true;
        self.positions_invalid = true;

        let width = LinkWidth::new_checked(link_width).ok_or(RepackError::ErrorSplitSubtable)?;
        let moved = self
            .vertices
            .get_mut(old_parent_idx as usize)
            .ok_or(RepackError::GraphErrorInvalidObjIndex)?
            .real_links
            .take_mapped(target);

        let count = self.vertices.len();
        for ((new_parent_idx, new_pos), link) in moved {
            let child_idx = link.obj_idx();
            if new_parent_idx as usize >= count || child_idx as usize >= count {
                return Err(RepackError::GraphErrorInvalidObjIndex);
            }
            self.vertices[new_parent_idx as usize].add_link(width, child_idx, new_pos, false);

            let child_v = &mut self.vertices[child_idx as usize];
            child_v.remove_parent(old_parent_idx, 1, false);
            child_v.add_parent(new_parent_idx, false);
        }
        Ok(())
    }

    fn update_vertex_data(&mut self, vertex_idx: ObjIdx, data: &[u8]) -> Result<(), RepackError> {
        let v = self
            .vertex(vertex_idx)
            .ok_or(RepackError::GraphErrorInvalidObjIndex)?;

        let data_len = data.len();
        let table_size = v.table_size();
        if data_len <= table_size {
            let v = self
                .mut_vertex(vertex_idx)
                .ok_or(RepackError::GraphErrorInvalidVertex)?;
            v.tail = v.head + data_len;

            self.vertex_data_mut(vertex_idx)
                .ok_or(RepackError::GraphErrorInvalidVertex)?
                .copy_from_slice(data);
        } else {
            let head = self.data.len();
            self.data.extend_from_slice(data);
            let v = self
                .mut_vertex(vertex_idx)
                .ok_or(RepackError::GraphErrorInvalidVertex)?;

            v.head = head;
            v.tail = head + data_len;
        }
        Ok(())
    }

    // Creates a new child vertex and remap the old child to it.
    // This fn can only be used to remap real child
    // Return the index of newly created vertex
    fn remap_child(
        &mut self,
        parent: ObjIdx,
        old_child: ObjIdx,
        pos: u32,
    ) -> Result<ObjIdx, RepackError> {
        let new_child = self.duplicate_vertex(old_child, true)?;
        self.mut_vertex(old_child)
            .ok_or(RepackError::GraphErrorInvalidObjIndex)?
            .remove_parent(parent, 1, false);
        self.mut_vertex(new_child)
            .ok_or(RepackError::GraphErrorInvalidObjIndex)?
            .add_parent(parent, false);
        self.mut_vertex(parent)
            .ok_or(RepackError::GraphErrorInvalidObjIndex)?
            .remap_child(pos, new_child)?;
        Ok(new_child)
    }

    /// Ensures the child vertex is unique for the given parent at specified position.
    ///
    /// If the child has at most one real incoming edge, returns the original child index.
    /// If the child has more than one real incoming edge (including duplicate links from
    /// the same parent), creates a newly duplicated vertex, remaps the parent's edge to it,
    /// and returns the new index.
    ///
    /// Note:
    /// Must be called with a "real" child index, as sharing logic
    /// is restricted to real incoming edges.
    /// User's responsible to make sure child index at specified position is correct
    fn unshared_child(
        &mut self,
        parent: ObjIdx,
        child: ObjIdx,
        pos: u32,
    ) -> Result<ObjIdx, RepackError> {
        if self
            .vertex(child)
            .ok_or(RepackError::GraphErrorInvalidVertex)?
            .real_incoming_edges()
            <= 1
        {
            return Ok(child);
        }

        self.remap_child(parent, child, pos)
    }
}

// BFS graph traversal starting at start_idx.
//
// The visit_edge function will be called once for the root node and then for each traversed edge
// with the following signature:
//
// visit_edge(parent: Option<ObjIdx>, link: Option<&Link>, child: ObjIdx, depth: usize) -> bool
//
// Where a return value of false signals that traversal should not continue into child's outgoing
// edges. parent/child are the vertex indices. depth starts at 0 for the root node.
// parent and link will be None when called for entering the root node at the start of the traversal.
//
// This traversal does not use a visited set internally, it is the responsibility of visit_edge
// to track and filter visited nodes if required for the particular traversal.
//
// If real_links_only is set then virtual links are not enumerated at all. A shared object can
// carry a virtual link for each of its users, so traversals which are run once per user and
// have no use for the virtual links should set this.
fn traverse_directed_bfs<VisitEdgeFunc>(
    queue: &mut Vec<ObjIdx>,
    vertices: &[Vertex],
    start_idx: ObjIdx,
    real_links_only: bool,
    mut visit_edge: VisitEdgeFunc,
) -> Result<(), RepackError>
where
    VisitEdgeFunc: FnMut(Option<ObjIdx>, Option<&Link>, ObjIdx, usize) -> Result<bool, RepackError>,
{
    let num_v = vertices.len();
    if num_v == 0 {
        return Ok(());
    }
    if start_idx as usize >= num_v {
        return Err(RepackError::GraphErrorInvalidObjIndex);
    }

    if !visit_edge(None, None, start_idx, 0)? {
        return Ok(());
    }

    queue.resize(vertices.len(), 0);
    let mut head = 0;
    queue[0] = start_idx;
    let mut tail = 1;

    let mut depth = 0;
    while head < tail {
        let level_end = tail;
        while head < level_end {
            let node_idx = queue[head];
            head += 1;

            let v = &vertices[node_idx as usize];
            let virtual_links = if real_links_only {
                &[][..]
            } else {
                v.virtual_links.as_slice()
            };
            for l in v.real_links.iter().chain(virtual_links.iter()) {
                let child_idx = l.obj_idx();
                if child_idx as usize >= num_v {
                    return Err(RepackError::GraphErrorInvalidObjIndex);
                }
                if !visit_edge(Some(node_idx), Some(l), child_idx, depth + 1)? {
                    continue;
                }
                if tail >= num_v {
                    return Err(RepackError::GraphErrorInvalidObjIndex);
                }
                queue[tail] = child_idx;
                tail += 1;
            }
        }
        depth += 1;
    }
    Ok(())
}

fn serialize_link(
    s: &mut Serializer,
    link: &Link,
    link_pos: usize,
    start: usize,
    obj_size: usize,
    id_map: &[ObjIdx],
) -> Result<(), SerializeErrorFlags> {
    let link_width = link.link_width() as usize;
    if link_width == 0 {
        return Ok(());
    }
    // Compare without summing so a large position cannot wrap around.
    // ref: <https://github.com/harfbuzz/harfbuzz/commit/c8e9f14fd371f0ce97d4b5a49680087e13c627a5>
    if link_pos > obj_size || obj_size - link_pos < link_width {
        return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER));
    }

    let Some(offset_pos) = start.checked_add(link_pos) else {
        return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER));
    };
    let Some(offset_end) = offset_pos.checked_add(link_width) else {
        return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER));
    };
    let Some(offset_data) = s.get_mut_data(offset_pos..offset_end) else {
        return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER));
    };

    offset_data.fill(0);
    let new_obj_idx = id_map
        .get(link.obj_idx() as usize)
        .ok_or_else(|| s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER))?;

    s.add_link(
        offset_pos..offset_end,
        *new_obj_idx,
        link.whence(),
        link.bias(),
        link.is_signed(),
    )
}

#[cfg(test)]
pub(crate) mod test {
    use super::*;
    use crate::serialize::OffsetWhence;
    use read_fonts::types::{FixedSize, Offset16, Offset24, Offset32, Scalar};
    use std::ops::Index;

    impl Vertex {
        // zeros all offsets
        fn normalize(&mut self, data_bytes: &mut [u8]) {
            self.real_links.sort_if_needed();
            let head = self.head;
            for l in self.real_links() {
                let pos = head + l.position() as usize;
                let width = l.link_width() as u8;
                data_bytes
                    .get_mut(pos..pos + width as usize)
                    .unwrap()
                    .fill(0);
            }
        }

        //TODO: add debugging messages
        fn equals(&self, other: &Self, this_graph: &Graph, other_graph: &Graph) -> bool {
            if self.as_bytes(this_graph) != other.as_bytes(other_graph) {
                return false;
            }

            let real_links = self.real_links();
            let other_real_links = other.real_links();
            if real_links.len() != other_real_links.len() {
                return false;
            }

            for (link_a, link_b) in real_links.iter().zip(other_real_links.iter()) {
                if !links_equal(link_a, link_b, this_graph, other_graph) {
                    return false;
                }
            }
            true
        }

        fn as_bytes<'a>(&self, graph: &'a Graph) -> &'a [u8] {
            let head = self.head;
            let table_size = self.table_size();
            graph.data.get(head..head + table_size).unwrap()
        }
    }

    impl Index<usize> for RealLinks {
        type Output = Link;

        fn index(&self, index: usize) -> &Self::Output {
            let vec = match self {
                RealLinks::Unsorted(v) | RealLinks::Sorted(v) => v,
            };
            &vec[index]
        }
    }

    fn links_equal(link_a: &Link, link_b: &Link, graph_a: &Graph, graph_b: &Graph) -> bool {
        if !link_a.partial_equals(link_b) {
            return false;
        }

        let obj_a = link_a.obj_idx();
        let obj_b = link_b.obj_idx();
        graph_a.vertices[obj_a as usize].equals(&graph_b.vertices[obj_b as usize], graph_a, graph_b)
    }

    impl Graph {
        pub(crate) fn normalize(&mut self) {
            for v in self.vertices.iter_mut() {
                v.normalize(&mut self.data);
            }
        }
    }

    impl PartialEq for Graph {
        fn eq(&self, other: &Self) -> bool {
            self.root().equals(other.root(), self, other)
        }
    }

    pub(crate) fn extend(s: &mut Serializer, bytes: &[u8], len: usize) {
        s.embed_bytes(&bytes[0..len]).unwrap();
    }

    pub(crate) fn start_object(s: &mut Serializer, bytes: &[u8], len: usize) {
        s.push().unwrap();
        extend(s, bytes, len);
    }

    pub(crate) fn add_object(s: &mut Serializer, bytes: &[u8], len: usize, shared: bool) -> ObjIdx {
        start_object(s, bytes, len);
        s.pop_pack(shared).unwrap()
    }

    fn add_typed_offset<T: Scalar>(s: &mut Serializer, obj_idx: ObjIdx) {
        let offset_pos = s.allocate_size(T::RAW_BYTE_LEN, true).unwrap();
        s.add_link(
            offset_pos..offset_pos + T::RAW_BYTE_LEN,
            obj_idx,
            OffsetWhence::Head,
            0,
            false,
        )
        .unwrap();
    }

    pub(crate) fn add_offset(s: &mut Serializer, obj_idx: ObjIdx) {
        add_typed_offset::<Offset16>(s, obj_idx);
    }

    pub(crate) fn add_24_offset(s: &mut Serializer, obj_idx: ObjIdx) {
        add_typed_offset::<Offset24>(s, obj_idx);
    }

    pub(crate) fn add_wide_offset(s: &mut Serializer, obj_idx: ObjIdx) {
        add_typed_offset::<Offset32>(s, obj_idx);
    }

    pub(crate) fn add_virtual_offset(s: &mut Serializer, obj_idx: ObjIdx) {
        s.add_virtual_link(obj_idx).unwrap()
    }

    fn populate_serializer_complex_2(s: &mut Serializer) {
        let _ = s.start_serialize();
        let obj_5 = add_object(s, b"mn", 2, false);
        let obj_4 = add_object(s, b"jkl", 3, false);

        start_object(s, b"ghi", 3);
        add_offset(s, obj_4);
        let obj_3 = s.pop_pack(false).unwrap();

        start_object(s, b"def", 3);
        add_offset(s, obj_3);
        let obj_2 = s.pop_pack(false).unwrap();

        start_object(s, b"abc", 3);
        add_offset(s, obj_2);
        add_offset(s, obj_4);
        add_offset(s, obj_5);
        s.pop_pack(false);

        s.end_serialize();
    }

    fn populate_serializer_complex_3(s: &mut Serializer) {
        let _ = s.start_serialize();
        let obj_6 = add_object(s, b"opqrst", 6, false);
        let obj_5 = add_object(s, b"mn", 2, false);

        start_object(s, b"jkl", 3);
        add_offset(s, obj_6);
        let obj_4 = s.pop_pack(false).unwrap();

        start_object(s, b"ghi", 3);
        add_offset(s, obj_4);
        let obj_3 = s.pop_pack(false).unwrap();

        start_object(s, b"def", 3);
        add_offset(s, obj_3);
        let obj_2 = s.pop_pack(false).unwrap();

        start_object(s, b"abc", 3);
        add_offset(s, obj_2);
        add_offset(s, obj_4);
        add_offset(s, obj_5);
        s.pop_pack(false).unwrap();

        s.end_serialize();
    }

    fn populate_serializer_simple(s: &mut Serializer) {
        let _ = s.start_serialize();
        let obj_1 = add_object(s, b"ghi", 3, false);
        let obj_2 = add_object(s, b"def", 3, false);
        start_object(s, b"abc", 3);
        add_offset(s, obj_2);
        add_offset(s, obj_1);
        s.pop_pack(false);
        s.end_serialize();
    }

    pub(crate) fn populate_serializer_with_overflow(s: &mut Serializer) {
        let large_bytes = [b'a'; 50000];
        let _ = s.start_serialize();
        let obj_1 = add_object(s, &large_bytes, 10000, false);
        let obj_2 = add_object(s, &large_bytes, 20000, false);
        let obj_3 = add_object(s, &large_bytes, 50000, false);

        start_object(s, b"abc", 3);
        add_offset(s, obj_3);
        add_offset(s, obj_2);
        add_offset(s, obj_1);
        s.pop_pack(false);

        s.end_serialize();
    }

    pub(crate) fn populate_serializer_with_dedup_overflow(s: &mut Serializer) {
        let large_bytes = [b'a'; 70000];
        let _ = s.start_serialize();
        let obj_1 = add_object(s, b"def", 3, false);

        start_object(s, &large_bytes, 60000);
        add_offset(s, obj_1);
        let obj_2 = s.pop_pack(false).unwrap();

        start_object(s, &large_bytes, 10000);
        add_offset(s, obj_2);
        add_offset(s, obj_1);
        s.pop_pack(false);

        s.end_serialize();
    }

    #[test]
    fn test_graph_serialize() {
        let buf_size = 100;
        let mut s1 = Serializer::new(buf_size).unwrap();
        populate_serializer_simple(&mut s1);
        let graph = Graph::from_serializer(s1).unwrap();

        let mut s2 = Serializer::new(buf_size).unwrap();
        populate_serializer_simple(&mut s2);
        let expected_bytes = s2.copy_bytes();
        let out = graph.serialize().unwrap();
        assert_eq!(out, expected_bytes);
    }

    #[test]
    fn test_sort_shortest() {
        let buf_size = 100;
        let mut a = Serializer::new(buf_size).unwrap();
        let mut e = Serializer::new(buf_size).unwrap();
        populate_serializer_complex_2(&mut a);

        let mut graph = Graph::from_serializer(a).unwrap();
        assert!(graph.sort_shortest_distance().is_ok());
        graph.normalize();

        // Expected graph
        let _ = e.start_serialize();

        let jkl = add_object(&mut e, b"jkl", 3, false);
        start_object(&mut e, b"ghi", 3);
        add_offset(&mut e, jkl);
        let ghi = e.pop_pack(false).unwrap();

        start_object(&mut e, b"def", 3);
        add_offset(&mut e, ghi);
        let def = e.pop_pack(false).unwrap();

        let mn = add_object(&mut e, b"mn", 2, false);

        start_object(&mut e, b"abc", 3);
        add_offset(&mut e, def);
        add_offset(&mut e, jkl);
        add_offset(&mut e, mn);
        e.pop_pack(false);
        e.end_serialize();

        let mut expected_graph = Graph::from_serializer(e).unwrap();
        expected_graph.normalize();

        assert_eq!(graph, expected_graph);
    }

    #[test]
    fn test_has_overflows_1() {
        let buf_size = 100;
        let mut s = Serializer::new(buf_size).unwrap();
        populate_serializer_complex_2(&mut s);
        let mut graph = Graph::from_serializer(s).unwrap();

        assert!(!graph.has_overflows());
    }

    #[test]
    fn test_has_overflows_2() {
        let buf_size = 160000;
        let mut s = Serializer::new(buf_size).unwrap();
        populate_serializer_with_overflow(&mut s);
        let mut graph = Graph::from_serializer(s).unwrap();

        assert!(graph.has_overflows());
    }

    #[test]
    fn test_has_overflows_3() {
        let buf_size = 160000;
        let mut s = Serializer::new(buf_size).unwrap();
        populate_serializer_with_dedup_overflow(&mut s);
        let mut graph = Graph::from_serializer(s).unwrap();

        assert!(graph.has_overflows());
    }

    #[test]
    fn test_duplicate_leaf() {
        let buf_size = 100;
        let mut a = Serializer::new(buf_size).unwrap();
        populate_serializer_complex_2(&mut a);
        let mut graph = Graph::from_serializer(a).unwrap();
        graph.normalize();

        let mut e = Serializer::new(buf_size).unwrap();
        e.start_serialize().unwrap();

        let mn = add_object(&mut e, b"mn", 2, false);
        let jkl_2 = add_object(&mut e, b"jkl", 3, false);

        start_object(&mut e, b"ghi", 3);
        add_offset(&mut e, jkl_2);
        let ghi = e.pop_pack(false).unwrap();

        start_object(&mut e, b"def", 3);
        add_offset(&mut e, ghi);
        let def = e.pop_pack(false).unwrap();

        let jkl_1 = add_object(&mut e, b"jkl", 3, false);

        start_object(&mut e, b"abc", 3);
        add_offset(&mut e, def);
        add_offset(&mut e, jkl_1);
        add_offset(&mut e, mn);

        e.pop_pack(false).unwrap();

        let mut expected = Graph::from_serializer(e).unwrap();
        expected.normalize();
        assert_eq!(graph, expected);
    }

    #[test]
    fn test_duplicate_interior() {
        let buf_size = 100;
        let mut c = Serializer::new(buf_size).unwrap();
        populate_serializer_complex_3(&mut c);
        let mut graph = Graph::from_serializer(c).unwrap();
        graph.remap_child(3, 2, 3).unwrap();

        let data_bytes = &graph.data;
        let obj_6 = &graph.vertices[6];
        assert_eq!(data_bytes.get(obj_6.head..obj_6.head + 3).unwrap(), b"jkl");
        assert_eq!(obj_6.real_links().len(), 1);
        assert_eq!(obj_6.real_links()[0].obj_idx(), 0);

        let obj_5 = &graph.vertices[5];
        assert_eq!(data_bytes.get(obj_5.head..obj_5.head + 3).unwrap(), b"abc");
        assert_eq!(obj_5.real_links().len(), 3);
        let child_idxes: IntSet<u32> = obj_5.real_links.iter().map(|l| l.obj_idx()).collect();
        assert!(child_idxes.contains(4));
        assert!(child_idxes.contains(2));
        assert!(child_idxes.contains(1));

        let obj_4 = &graph.vertices[4];
        assert_eq!(data_bytes.get(obj_4.head..obj_4.head + 3).unwrap(), b"def");
        assert_eq!(obj_4.real_links().len(), 1);
        assert_eq!(obj_4.real_links()[0].obj_idx(), 3);

        let obj_3 = &graph.vertices[3];
        assert_eq!(data_bytes.get(obj_3.head..obj_3.head + 3).unwrap(), b"ghi");
        assert_eq!(obj_3.real_links().len(), 1);
        assert_eq!(obj_3.real_links()[0].obj_idx(), 6);

        let obj_2 = &graph.vertices[2];
        assert_eq!(data_bytes.get(obj_2.head..obj_2.head + 3).unwrap(), b"jkl");
        assert_eq!(obj_2.real_links().len(), 1);
        assert_eq!(obj_2.real_links()[0].obj_idx(), 0);

        let obj_1 = &graph.vertices[1];
        assert_eq!(data_bytes.get(obj_1.head..obj_1.head + 2).unwrap(), b"mn");
        assert!(obj_1.real_links.is_empty());

        let obj_0 = &graph.vertices[0];
        assert_eq!(
            data_bytes.get(obj_0.head..obj_0.head + 6).unwrap(),
            b"opqrst"
        );
        assert!(obj_0.real_links.is_empty());
    }

    #[test]
    fn test_shared_node_with_virtual_links() {
        let buf_size = 100;
        let mut c = Serializer::new(buf_size).unwrap();

        c.start_serialize().unwrap();
        let obj_b = add_object(&mut c, b"b", 1, false);
        let obj_c = add_object(&mut c, b"c", 1, false);

        start_object(&mut c, b"d", 1);
        add_virtual_offset(&mut c, obj_b);
        let obj_d_1 = c.pop_pack(true).unwrap();

        start_object(&mut c, b"d", 1);
        add_virtual_offset(&mut c, obj_c);
        let obj_d_2 = c.pop_pack(true).unwrap();

        assert_eq!(obj_d_1, obj_d_2);

        start_object(&mut c, b"a", 1);
        add_offset(&mut c, obj_b);
        add_offset(&mut c, obj_c);
        add_offset(&mut c, obj_d_1);
        add_offset(&mut c, obj_d_2);
        c.pop_pack(true).unwrap();
        c.end_serialize();

        let graph = Graph::from_serializer(c).unwrap();
        let d_1 = &graph.vertices[obj_d_1 as usize];
        assert_eq!(d_1.virtual_links.len(), 2);
        assert_eq!(d_1.virtual_links[0].obj_idx(), obj_b);
        assert_eq!(d_1.virtual_links[1].obj_idx(), obj_c);
    }

    #[test]
    fn test_deep_graph_traversal() {
        let buf_size = 1_000_000;
        let mut s = Serializer::new(buf_size).unwrap();
        s.start_serialize().unwrap();
        let mut prev = add_object(&mut s, b"leaf", 4, false);
        for _ in 0..2000 {
            start_object(&mut s, b"node", 4);
            add_offset(&mut s, prev);
            prev = s.pop_pack(false).unwrap();
        }
        s.end_serialize();

        let mut graph = Graph::from_serializer(s).unwrap();

        // Test find_subgraph_nodes (set)
        let mut visited_set = IntSet::empty();
        let mut queue = Vec::new();
        graph
            .find_subgraph_nodes(graph.root_idx(), &mut visited_set, &mut queue)
            .unwrap();
        assert_eq!(visited_set.len(), 2001);

        // Test find_subgraph_size
        let mut size_set = IntSet::empty();
        let mut queue = Vec::new();
        let sz = graph
            .find_subgraph_size(graph.root_idx(), &mut size_set, &mut queue, u16::MAX)
            .unwrap();
        assert_eq!(sz, 4 + 2000 * 6);

        // Test find_subgraph_nodes_incoming_edges (map)
        let mut map = FastHashMap::default();
        map.insert(graph.root_idx(), 1);
        graph
            .find_subgraph_nodes_incoming_edges(graph.root_idx(), &mut map)
            .unwrap();
        assert_eq!(map.len(), 2001);

        // Test assign_spaces (which exercises find_connected_nodes and find_space_roots)
        assert!(graph.assign_spaces().is_ok());

        // Test duplicate_subgraph
        let mut index_map = FastHashMap::default();
        let mut visited = IntSet::empty();
        assert!(graph
            .duplicate_subgraph(graph.root_idx(), &mut index_map, &mut visited)
            .is_ok());
        assert_eq!(index_map.len(), 2001);
    }

    // Only overflows up to and including the one being resolved contribute parents
    // to the duplication, matching HarfBuzz.
    // ref: <https://github.com/harfbuzz/harfbuzz/blob/879be16fd/src/hb-repacker.hh#L246>
    #[test]
    fn test_resolve_shared_overflow_uses_preceding_parents() {
        let mut s = Serializer::new(100).unwrap();
        s.start_serialize().unwrap();
        let child = add_object(&mut s, b"c", 1, false);

        let mut parents = [0; 3];
        for (i, p) in parents.iter_mut().enumerate() {
            start_object(&mut s, &[b'p', b'0' + i as u8], 2);
            add_offset(&mut s, child);
            *p = s.pop_pack(false).unwrap();
        }

        start_object(&mut s, b"r", 1);
        for p in parents {
            add_offset(&mut s, p);
        }
        s.pop_pack(false).unwrap();
        s.end_serialize();

        let mut graph = Graph::from_serializer(s).unwrap();
        graph.update_parents().unwrap();
        let overflows: Vec<Overflow> = parents
            .iter()
            .map(|p| Overflow(((*p as u64) << 32) | child as u64))
            .collect();

        // Resolving the second overflow must only reassign the first two parents.
        assert!(graph.process_overflows(&overflows[..2]).unwrap());
        let child_of = |g: &Graph, p: ObjIdx| g.vertices[p as usize].real_links()[0].obj_idx();
        let clone = child_of(&graph, parents[0]);
        assert_ne!(clone, child);
        assert_eq!(child_of(&graph, parents[1]), clone);
        assert_eq!(child_of(&graph, parents[2]), child);
    }

    // Duplicating a child for all of its parents is refused, but a later overflow that only
    // has some of them before it can still be resolved.
    #[test]
    fn test_process_overflows_retries_with_fewer_parents() {
        let mut s = Serializer::new(100).unwrap();
        s.start_serialize().unwrap();
        let child = add_object(&mut s, b"c", 1, false);

        let mut parents = [0; 2];
        for (i, p) in parents.iter_mut().enumerate() {
            start_object(&mut s, &[b'p', b'0' + i as u8], 2);
            add_offset(&mut s, child);
            add_offset(&mut s, child);
            *p = s.pop_pack(false).unwrap();
        }

        start_object(&mut s, b"r", 1);
        for p in parents {
            add_offset(&mut s, p);
        }
        s.pop_pack(false).unwrap();
        s.end_serialize();

        let mut graph = Graph::from_serializer(s).unwrap();
        graph.update_parents().unwrap();
        let overflow = |p: ObjIdx| Overflow(((p as u64) << 32) | child as u64);
        let overflows = [
            overflow(parents[0]),
            overflow(parents[0]),
            overflow(parents[1]),
            overflow(parents[1]),
        ];

        // Both links of p0 move to one clone, p1 keeps the original child.
        assert!(graph.process_overflows(&overflows).unwrap());
        let links = |g: &Graph, p: ObjIdx| -> Vec<ObjIdx> {
            g.vertices[p as usize]
                .real_links()
                .iter()
                .map(|l| l.obj_idx())
                .collect()
        };
        let clone = links(&graph, parents[0])[0];
        assert_ne!(clone, child);
        assert_eq!(links(&graph, parents[0]), [clone, clone]);
        assert_eq!(links(&graph, parents[1]), [child, child]);
    }

    // Positions that don't fit in a u32 are saturated, and links involving them are reported
    // as overflowing.
    #[test]
    fn test_saturated_positions_overflow() {
        let mut s = Serializer::new(100).unwrap();
        s.start_serialize().unwrap();
        let child = add_object(&mut s, b"child", 5, false);
        start_object(&mut s, b"p", 1);
        add_offset(&mut s, child);
        let parent = s.pop_pack(false).unwrap();
        s.end_serialize();

        let mut graph = Graph::from_serializer(s).unwrap();
        graph.sort_shortest_distance().unwrap();
        assert!(!graph.has_overflows());

        graph.update_positions();
        graph.vertices[child as usize].start = u32::MAX;
        let link = graph.vertices[parent as usize].real_links()[0];
        assert!(graph.offset_overflows(&graph.vertices[parent as usize], &link));
    }

    // An overflowing root whose subgraph is already isolated (so no duplication is
    // needed) must still be moved into a new space.
    // ref: <https://github.com/harfbuzz/harfbuzz/commit/22248564c1eb107ba51dced50cc4d8b904e02808>
    #[test]
    fn test_try_isolating_already_isolated_roots() {
        let large_bytes = [b'a'; 60000];
        let mut s = Serializer::new(160000).unwrap();
        s.start_serialize().unwrap();
        let obj_d = add_object(&mut s, b"d", 1, false);
        let obj_e = add_object(&mut s, b"e", 1, false);

        start_object(&mut s, &large_bytes, 60000);
        add_offset(&mut s, obj_d);
        let obj_b = s.pop_pack(false).unwrap();

        start_object(&mut s, &large_bytes, 60000);
        add_offset(&mut s, obj_e);
        let obj_c = s.pop_pack(false).unwrap();

        start_object(&mut s, b"a", 1);
        add_wide_offset(&mut s, obj_b);
        add_wide_offset(&mut s, obj_c);
        s.pop_pack(false).unwrap();
        s.end_serialize();

        let mut graph = Graph::from_serializer(s).unwrap();
        graph.update_parents().unwrap();
        // Put both disjoint 32-bit subgraphs into the same space.
        graph.vertices[obj_b as usize].space = 1;
        graph.vertices[obj_c as usize].space = 1;
        graph.num_roots_for_space = vec![1, 2];
        graph.sort_shortest_distance().unwrap();

        let overflows = graph.overflows();
        assert!(!overflows.is_empty());

        assert!(graph.try_isolating_subgraphs(&overflows).unwrap());
        assert_eq!(graph.num_roots_for_space, vec![1, 1, 1]);
        let mut spaces = [
            graph.vertices[obj_b as usize].space,
            graph.vertices[obj_c as usize].space,
        ];
        spaces.sort();
        assert_eq!(spaces, [1, 2]);

        graph.sort_shortest_distance().unwrap();
        assert!(!graph.has_overflows());
    }

    #[test]
    fn test_32bit_roots_traversal() {
        let buf_size = 1000;
        let mut s = Serializer::new(buf_size).unwrap();
        s.start_serialize().unwrap();
        let leaf1 = add_object(&mut s, b"l1  ", 4, false);
        let leaf2 = add_object(&mut s, b"l2  ", 4, false);

        start_object(&mut s, b"mid ", 4);
        add_wide_offset(&mut s, leaf1);
        let mid = s.pop_pack(false).unwrap();

        start_object(&mut s, b"root", 4);
        add_offset(&mut s, mid);
        add_wide_offset(&mut s, leaf2);
        s.pop_pack(false).unwrap();
        s.end_serialize();

        let graph = Graph::from_serializer(s).unwrap();

        let mut roots = IntSet::empty();
        let mut queue = Vec::new();
        Graph::find_32bit_roots(
            &graph.vertices,
            graph.root_idx(),
            &mut roots,
            &mut queue,
            &mut 0,
        )
        .unwrap();
        assert!(roots.contains(leaf1 as u32));
        assert!(roots.contains(leaf2 as u32));
        assert!(!roots.contains(mid));
        assert_eq!(roots.len(), 2);

        // Test case where DFS fails but BFS succeeds:
        // root -16-> a
        // root -32-> a
        // a -32-> b
        //
        // DFS will first explore the 16 bit link to a and then recurse the 32 bit link from a to b
        // and consider b a root. However, b should not be a root since it's not a top level 32 bit link.
        // BFS will handle this correctly by discovering a as a top level root and then avoiding further
        // exploring it.
        let mut s2 = Serializer::new(buf_size).unwrap();
        s2.start_serialize().unwrap();
        let b = add_object(&mut s2, b"b", 1, false);

        start_object(&mut s2, b"a", 1);
        add_wide_offset(&mut s2, b);
        let a = s2.pop_pack(false).unwrap();

        start_object(&mut s2, b"r", 1);
        add_offset(&mut s2, a);
        add_wide_offset(&mut s2, a);
        s2.pop_pack(false).unwrap();
        s2.end_serialize();

        let graph2 = Graph::from_serializer(s2).unwrap();

        let mut roots2 = IntSet::empty();
        let mut queue = Vec::new();
        Graph::find_32bit_roots(
            &graph2.vertices,
            graph2.root_idx(),
            &mut roots2,
            &mut queue,
            &mut 0,
        )
        .unwrap();
        assert_eq!(roots2.len(), 1);
        assert!(roots2.contains(a));
        assert!(!roots2.contains(b as u32));
    }

    #[test]
    fn connected_space_roots_preserve_all_incoming_edges() {
        let mut s = Serializer::new(1024).unwrap();
        s.start_serialize().unwrap();
        let a = add_object(&mut s, &[0u8; 2], 2, false);
        let b = add_object(&mut s, b"bb", 2, false);
        s.push().unwrap();
        add_wide_offset(&mut s, a);
        add_wide_offset(&mut s, b);
        s.pop_pack(false).unwrap();
        s.end_serialize();
        let mut graph = Graph::from_serializer(s).unwrap();
        // A later-created child models the forward edges introduced by
        // extension promotion or duplication during repacking.
        graph
            .add_parent_child_link(a, b, LinkWidth::Two, 0, false)
            .unwrap();
        graph.sort_shortest_distance().unwrap();
        let count = graph.vertices.len();
        assert!(graph.assign_spaces().unwrap());
        assert_eq!(graph.vertices.len(), count);
        graph.sort_shortest_distance().unwrap();
        graph.is_fully_connected().unwrap();
    }

    #[test]
    fn nested_wide_offsets_form_spaces_within_the_budget() {
        for count in [2, MAX_SPACES] {
            let mut s = Serializer::new(count * 16 + 1024).unwrap();
            s.start_serialize().unwrap();
            let leaves: Vec<_> = (0..count)
                .map(|i| add_object(&mut s, &(i as u32).to_be_bytes(), 4, false))
                .collect();
            s.push().unwrap();
            for leaf in &leaves {
                add_wide_offset(&mut s, *leaf);
            }
            let list = s.pop_pack(false).unwrap();
            s.push().unwrap();
            add_wide_offset(&mut s, list);
            s.pop_pack(false).unwrap();
            s.end_serialize();
            let mut graph = Graph::from_serializer(s).unwrap();
            // The list stands in for a GSUB/GPOS LookupList2.
            graph.set_wide_lookup_list(Some(list));
            let (roots, _) = graph.find_space_roots().unwrap();
            if count < MAX_SPACES {
                assert_eq!(roots.len(), count as u64);
                assert!(leaves.iter().all(|idx| roots.contains(*idx)));
            } else {
                assert_eq!(roots.len(), 1);
                assert!(roots.contains(list));
            }
            assert!(graph.assign_spaces().unwrap());
            assert!(graph.num_roots_for_space.len() < MAX_SPACES);
            graph.sort_shortest_distance().unwrap();
            graph.is_fully_connected().unwrap();
        }
    }

    #[test]
    fn sorting_work_is_limited_over_the_life_of_a_graph() {
        let mut s = Serializer::new(1024).unwrap();
        s.start_serialize().unwrap();
        let a = add_object(&mut s, b"aa", 2, false);
        let b = add_object(&mut s, b"bb", 2, false);
        s.push().unwrap();
        add_offset(&mut s, a);
        add_offset(&mut s, b);
        s.pop_pack(false).unwrap();
        s.end_serialize();
        let mut graph = Graph::from_serializer(s).unwrap();
        let count = graph.vertices.len();
        graph.sort_shortest_distance().unwrap();
        assert_eq!(graph.sorted_vertices, count);

        // Every sort is charged in full, and the budget runs out exactly at the limit.
        graph.sorted_vertices = MAX_SORTED_VERTICES - 2 * count;
        graph.sort_shortest_distance().unwrap();
        graph.sort_shortest_distance_if_needed().unwrap();
        assert_eq!(graph.sorted_vertices, MAX_SORTED_VERTICES);
        assert!(matches!(
            graph.sort_shortest_distance(),
            Err(RepackError::ErrorMaxOperationsExceeded)
        ));

        // Sorting links are charged over the life of the graph too.
        graph.sorted_vertices = 0;
        let num_links = 2;
        graph.sorted_links = MAX_SORTED_LINKS - num_links;
        graph.sort_shortest_distance().unwrap();
        assert_eq!(graph.sorted_links, MAX_SORTED_LINKS);
        assert!(matches!(
            graph.sort_shortest_distance(),
            Err(RepackError::ErrorMaxOperationsExceeded)
        ));
    }

    #[test]
    fn duplicated_bytes_are_limited_over_the_life_of_a_graph() {
        let mut s = Serializer::new(1024).unwrap();
        s.start_serialize().unwrap();
        let leaf = add_object(&mut s, b"leaf", 4, false);
        start_object(&mut s, b"shared", 6);
        add_offset(&mut s, leaf);
        let shared = s.pop_pack(false).unwrap();
        let mut parents = [0; 3];
        for (i, p) in parents.iter_mut().enumerate() {
            start_object(&mut s, &[b'p', b'0' + i as u8], 2);
            add_offset(&mut s, shared);
            *p = s.pop_pack(false).unwrap();
        }
        s.push().unwrap();
        for p in parents {
            add_offset(&mut s, p);
        }
        s.pop_pack(false).unwrap();
        s.end_serialize();
        let mut graph = Graph::from_serializer(s).unwrap();
        graph.sort_shortest_distance().unwrap();

        // A copy is charged for its table data and its links, whether or not the data is
        // copied right away.
        let copy_size = 8 + std::mem::size_of::<Link>();
        graph.duplicate_vertex(shared, false).unwrap();
        assert_eq!(graph.duplicated_bytes, copy_size);

        // The subtable splitters unshare children one parent at a time; the budget runs out
        // exactly at the limit and nothing is copied beyond it.
        graph.duplicated_bytes = MAX_DUPLICATED_BYTES - copy_size;
        let copy = graph.unshared_child(parents[0], shared, 2).unwrap();
        assert_ne!(copy, shared);
        assert_eq!(graph.duplicated_bytes, MAX_DUPLICATED_BYTES);
        let count = graph.vertices.len();
        let data_len = graph.data.len();
        assert!(matches!(
            graph.unshared_child(parents[1], shared, 2),
            Err(RepackError::ErrorMaxOperationsExceeded)
        ));
        assert_eq!(graph.vertices.len(), count);
        assert_eq!(graph.ordering.len(), count);
        assert_eq!(graph.data.len(), data_len);
    }

    // A parent with 16, 24 and 32 bit links into two space roots, one of which also has a 16
    // bit link and needs duplicating.
    #[test]
    fn wide_links_to_shared_space_roots_are_remapped() {
        let mut s = Serializer::new(1024).unwrap();
        s.start_serialize().unwrap();
        let a = add_object(&mut s, b"aa", 2, false);
        let b = add_object(&mut s, b"bb", 2, false);
        s.push().unwrap();
        add_24_offset(&mut s, a);
        add_offset(&mut s, a);
        add_wide_offset(&mut s, b);
        add_24_offset(&mut s, a);
        let parent = s.pop_pack(false).unwrap();
        s.push().unwrap();
        add_offset(&mut s, parent);
        s.pop_pack(false).unwrap();
        s.end_serialize();
        let mut graph = Graph::from_serializer(s).unwrap();
        graph.sort_shortest_distance().unwrap();

        let wide_links = graph.wide_links(&[a, b].into_iter().collect());
        assert_eq!(wide_links.len(), 2);
        assert_eq!(wide_links[&a], [(parent, 0), (parent, 3)]);
        assert_eq!(wide_links[&b], [(parent, 2)]);

        // The 16 bit link keeps a out of a space of its own, which gets a copy instead.
        let a_copy = graph.vertices.len() as ObjIdx;
        assert!(graph.assign_spaces().unwrap());
        assert_eq!(graph.vertices.len(), a_copy as usize + 1);
        let children: Vec<_> = graph.vertices[parent as usize]
            .real_links()
            .iter()
            .map(|l| l.obj_idx())
            .collect();
        assert_eq!(children, [a_copy, a, b, a_copy]);
        assert_eq!(graph.vertices[a as usize].incoming_edges(), 1);
        assert_eq!(graph.vertices[a_copy as usize].incoming_edges(), 2);
        assert_eq!(graph.vertices[a as usize].space, 0);
        assert_ne!(graph.vertices[a_copy as usize].space, 0);
        assert_ne!(
            graph.vertices[a_copy as usize].space,
            graph.vertices[b as usize].space
        );
    }

    // One parent links to thousands of space roots with 32 bit links, and to one of them many
    // more times. Walking all of the parent's links again for every root takes billions of
    // steps in a debug build.
    #[test]
    fn assign_spaces_visits_the_links_of_wide_parents_once() {
        const NUM_ROOTS: usize = 6000;
        const NUM_EXTRA_LINKS: usize = 100000;
        let mut s = Serializer::new(NUM_ROOTS * 8 + NUM_EXTRA_LINKS * 4 + 1024).unwrap();
        s.start_serialize().unwrap();
        let roots: Vec<_> = (0..NUM_ROOTS)
            .map(|i| add_object(&mut s, &(i as u32).to_be_bytes(), 4, false))
            .collect();
        s.push().unwrap();
        for root in &roots {
            add_wide_offset(&mut s, *root);
        }
        for _ in 0..NUM_EXTRA_LINKS {
            add_wide_offset(&mut s, roots[0]);
        }
        let parent = s.pop_pack(false).unwrap();
        s.push().unwrap();
        add_offset(&mut s, parent);
        s.pop_pack(false).unwrap();
        s.end_serialize();
        assert!(!s.in_error());

        let mut graph = Graph::from_serializer(s).unwrap();
        graph.sort_shortest_distance().unwrap();
        let count = graph.vertices.len();
        assert!(graph.assign_spaces().unwrap());
        // every root gets a space of its own, and nothing needs duplicating
        assert_eq!(graph.num_roots_for_space.len(), NUM_ROOTS + 1);
        assert_eq!(graph.vertices.len(), count);
        let spaces: IntSet<u32> = roots
            .iter()
            .map(|idx| graph.vertices[*idx as usize].space)
            .collect();
        assert_eq!(spaces.len(), NUM_ROOTS as u64);
        assert!(!spaces.contains(0));
    }

    // A child with many links below it, as a LigatureSet whose Ligatures have virtual links to
    // distinct Coverages. `tops` objects link to the child with 24 bit links, directly or through
    // an intermediate vertex of their own each.
    fn graph_with_shared_nested_child(
        tops: usize,
        num_links: usize,
        direct: bool,
    ) -> (Graph, ObjIdx) {
        let mut s = Serializer::new(tops * 32 + num_links * 2 + 1024).unwrap();
        s.start_serialize().unwrap();
        let leaf = add_object(&mut s, b"leaf", 4, false);
        start_object(&mut s, b"set ", 4);
        add_offset(&mut s, leaf);
        for _ in 0..num_links {
            add_offset(&mut s, leaf);
        }
        let shared = s.pop_pack(false).unwrap();
        let tops: Vec<_> = (0..tops)
            .map(|i| {
                let mut child = shared;
                if !direct {
                    start_object(&mut s, &(i as u32).to_be_bytes(), 4);
                    add_offset(&mut s, shared);
                    child = s.pop_pack(false).unwrap();
                }
                start_object(&mut s, &(i as u32).to_be_bytes(), 4);
                add_24_offset(&mut s, child);
                s.pop_pack(false).unwrap()
            })
            .collect();
        s.push().unwrap();
        for top in &tops {
            add_offset(&mut s, *top);
        }
        s.pop_pack(false).unwrap();
        s.end_serialize();
        assert!(!s.in_error());

        let mut graph = Graph::from_serializer(s).unwrap();
        graph.sort_shortest_distance().unwrap();
        (graph, shared)
    }

    // Searching the shared child again for every one of the 1000 links to it would walk more
    // links than MAX_ROOT_SEARCH_LINKS.
    #[test]
    fn space_roots_search_a_shared_child_once() {
        let (mut graph, shared) = graph_with_shared_nested_child(1000, 30_000, true);
        let (roots, _) = graph.find_space_roots().unwrap();
        assert_eq!(roots.len(), 1);
        assert!(roots.contains(shared));
        assert!(graph.assign_spaces().unwrap());
        assert_eq!(graph.num_roots_for_space.len(), 2);
    }

    // Distinct children of 24-bit links that share a large subgraph are bounded by
    // MAX_ROOT_SEARCH_LINKS.
    #[test]
    fn space_root_search_work_is_limited() {
        let (mut graph, _) = graph_with_shared_nested_child(10, 5_000, false);
        assert_eq!(graph.find_space_roots().unwrap().0.len(), 10);
        assert!(graph.assign_spaces().unwrap());

        let (mut graph, _) = graph_with_shared_nested_child(20, 5_000, false);
        graph.root_search_links = MAX_ROOT_SEARCH_LINKS - 50_000;
        assert!(matches!(
            graph.assign_spaces(),
            Err(RepackError::ErrorMaxOperationsExceeded)
        ));
        assert_eq!(graph.root_search_links, MAX_ROOT_SEARCH_LINKS);
    }

    // Repeated find_subgraph_size() walks over shared subgraphs are bounded by MAX_SIZED_LINKS,
    // and hitting the budget aborts BFS immediately without draining remaining queued links.
    #[test]
    fn find_subgraph_size_work_is_limited() {
        let (mut graph, shared) = graph_with_shared_nested_child(2, 5_000, false);
        let expected_sz = graph.vertices[shared as usize].table_size() + 4;
        let mut visited = IntSet::empty();
        let mut queue = Vec::new();
        let sz = graph
            .find_subgraph_size(shared, &mut visited, &mut queue, u16::MAX)
            .unwrap();
        assert_eq!(sz, expected_sz);
        let walked_once = graph.sized_links;
        assert!(walked_once > 5_000);

        graph.sized_links = MAX_SIZED_LINKS - walked_once;
        visited.clear();
        assert_eq!(
            graph
                .find_subgraph_size(shared, &mut visited, &mut queue, u16::MAX)
                .unwrap(),
            expected_sz
        );
        assert_eq!(graph.sized_links, MAX_SIZED_LINKS);

        visited.clear();
        assert!(matches!(
            graph.find_subgraph_size(shared, &mut visited, &mut queue, u16::MAX),
            Err(RepackError::ErrorMaxOperationsExceeded)
        ));
        assert_eq!(graph.sized_links, MAX_SIZED_LINKS);

        // Two-level fanout: root queues 10 children that each have 5,000 real links.
        // Budget runs out right after queueing the children; BFS must abort immediately
        // instead of draining all 50,000 child links.
        let mut s = Serializer::new(10 * 5_000 * 2 + 4096).unwrap();
        s.start_serialize().unwrap();
        let leaf = add_object(&mut s, b"leaf", 4, false);
        let children: Vec<_> = (0..10_u32)
            .map(|i| {
                start_object(&mut s, &i.to_be_bytes(), 4);
                add_offset(&mut s, leaf);
                for _ in 0..5_000 {
                    add_offset(&mut s, leaf);
                }
                s.pop_pack(false).unwrap()
            })
            .collect();
        s.push().unwrap();
        for c in &children {
            add_offset(&mut s, *c);
        }
        s.pop_pack(false).unwrap();
        s.end_serialize();
        let mut fanout = Graph::from_serializer(s).unwrap();
        fanout.sized_links = MAX_SIZED_LINKS - 11;
        visited.clear();
        assert!(matches!(
            fanout.find_subgraph_size(fanout.root_idx(), &mut visited, &mut queue, u16::MAX),
            Err(RepackError::ErrorMaxOperationsExceeded)
        ));
        assert_eq!(fanout.sized_links, MAX_SIZED_LINKS);
    }

    #[test]
    fn link_positions_are_checked_in_any_order() {
        use LinkWidth::{Four, Two};
        // a 12 byte object with links (position, width) to object 0
        let valid = |links: &[(u32, LinkWidth)], num_objs: usize| {
            let links = links.iter().map(|&(pos, width)| Link::new(width, 0, pos));
            Vertex::from_object(0, 12, links.collect(), Vec::new()).link_positions_valid(num_objs)
        };

        // in the order of their positions, and not
        assert!(valid(&[(0, Two), (2, Two), (4, Four), (8, Four)], 1));
        assert!(valid(&[(4, Four), (8, Four), (0, Two), (2, Two)], 1));
        // links that overlap, in order and not
        assert!(!valid(&[(0, Four), (2, Two)], 1));
        assert!(!valid(&[(2, Two), (2, Two)], 1));
        assert!(!valid(&[(2, Two), (8, Two), (0, Four)], 1));
        assert!(!valid(&[(8, Two), (4, Two), (8, Four)], 1));
        // a link past the end of the object, or to an object that doesn't exist
        assert!(!valid(&[(0, Two), (11, Two)], 1));
        assert!(!valid(&[(0, Two)], 0));
        // links whose position + width wraps past u32::MAX
        assert!(!valid(&[(u32::MAX, Two)], 1));
        assert!(!valid(&[(u32::MAX - 2, Four)], 1));
        assert!(!valid(&[(u32::MAX - 1, Two)], 1));
        // a link ending at u32::MAX must not wrap next_free to 0 and hide an overlap
        #[cfg(target_pointer_width = "64")]
        assert!(!Vertex::from_object(
            0,
            1_usize << 32,
            vec![
                Link::new(Two, 0, u32::MAX - 1),
                Link::new(Two, 0, u32::MAX - 1)
            ],
            Vec::new(),
        )
        .link_positions_valid(1));
    }

    // ref: <https://github.com/harfbuzz/harfbuzz/commit/c8e9f14fd371f0ce97d4b5a49680087e13c627a5>
    #[test]
    fn serialize_link_rejects_wrapping_and_oob_positions() {
        let link = Link::new(LinkWidth::Two, 0, u32::MAX);
        for (link_pos, start, obj_size) in [
            (usize::MAX, 0, 12),
            (u32::MAX as usize, 0, 12),
            (11, 0, 12),
            (2, usize::MAX - 1, 12),
            (2, usize::MAX - 2, 12),
        ] {
            let mut s = Serializer::new(32).unwrap();
            s.start_serialize().unwrap();
            assert_eq!(
                serialize_link(&mut s, &link, link_pos, start, obj_size, &[0]),
                Err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER)
            );
            assert_eq!(s.error(), SerializeErrorFlags::SERIALIZE_ERROR_OTHER);
        }
    }

    // The subtable splitters look up and move many links by position. A vertex built from the
    // serializer has unsorted links, here in reverse order of position.
    #[test]
    fn many_unsorted_links_are_found_and_moved_by_position() {
        let count = 20_000_u32;
        let new_link = |i: u32| Link::new(LinkWidth::Two, i, i * 2);
        let (parent, new_parent) = (count, count + 1);
        let mut graph = Graph::default();
        graph
            .vertices
            .resize_with(count as usize + 2, Vertex::default);
        graph.vertices[parent as usize].real_links =
            RealLinks::Unsorted((0..count).rev().map(new_link).collect());
        for i in 0..count {
            graph.vertices[i as usize].add_parent(parent, false);
        }

        // The first lookup sorts the links, so that it and the others are binary searches.
        for i in 0..count {
            assert_eq!(graph.index_for_position(parent, i * 2), Some(i));
        }
        assert!(matches!(
            graph.vertices[parent as usize].real_links,
            RealLinks::Sorted(_)
        ));
        assert_eq!(graph.index_for_position(parent, 1), None);
        assert_eq!(graph.index_for_position(parent, count * 2), None);

        // Moving the second half of the links in one pass keeps the remaining ones sorted, and
        // adds the moved ones to the new parent in order, at the same distance from its start.
        graph
            .distribute_children(parent, 2, |pos| {
                (count..count * 2)
                    .contains(&pos)
                    .then(|| (new_parent, pos - count))
            })
            .unwrap();
        for v in [parent, new_parent] {
            let links = &graph.vertices[v as usize].real_links;
            assert!(matches!(links, RealLinks::Sorted(_)));
            assert_eq!(links.len(), count as usize / 2);
        }
        for i in 0..count {
            let pos = i * 2;
            let (old_parent_links, new_parent_links) = if pos < count {
                assert_eq!(graph.index_for_position(parent, pos), Some(i));
                (1, 0)
            } else {
                assert_eq!(graph.index_for_position(parent, pos), None);
                assert_eq!(graph.index_for_position(new_parent, pos - count), Some(i));
                (0, 1)
            };
            let child = &graph.vertices[i as usize];
            assert_eq!(child.incoming_edges_from_parent(parent), old_parent_links);
            assert_eq!(
                child.incoming_edges_from_parent(new_parent),
                new_parent_links
            );
        }
    }

    #[test]
    fn distribute_children_splits_links_across_many_parents_in_one_pass() {
        let count = 2000_u32;
        let num_targets = 200_u32;
        let parent = count;
        let first_target = count + 1;
        let new_link = |i: u32| Link::new(LinkWidth::Two, i, i * 2);

        let mut graph = Graph::default();
        graph
            .vertices
            .resize_with((first_target + num_targets) as usize, Vertex::default);
        graph.vertices[parent as usize].real_links =
            RealLinks::Sorted((0..count).map(new_link).collect());
        for i in 0..count {
            graph.vertices[i as usize].add_parent(parent, false);
        }

        // Keep the first 100 links in `parent` and distribute the rest across `num_targets`
        // parents in reverse position order within each bucket to verify sorting.
        let kept = 100_u32;
        graph
            .distribute_children(parent, 2, |pos| {
                let idx = pos / 2;
                if idx < kept {
                    return None;
                }
                let rem = idx - kept;
                let bucket = rem % num_targets;
                let slot = (count - 1 - idx) / num_targets;
                Some((first_target + bucket, slot * 2))
            })
            .unwrap();

        assert!(matches!(
            graph.vertices[parent as usize].real_links,
            RealLinks::Sorted(_)
        ));
        assert_eq!(
            graph.vertices[parent as usize].real_links.len(),
            kept as usize
        );
        for b in 0..num_targets {
            let target = first_target + b;
            assert!(matches!(
                graph.vertices[target as usize].real_links,
                RealLinks::Sorted(_)
            ));
        }
        for i in 0..count {
            if i < kept {
                assert_eq!(graph.index_for_position(parent, i * 2), Some(i));
                let child = &graph.vertices[i as usize];
                assert_eq!(child.incoming_edges_from_parent(parent), 1);
            } else {
                let rem = i - kept;
                let target = first_target + (rem % num_targets);
                let slot = (count - 1 - i) / num_targets;
                assert_eq!(graph.index_for_position(parent, i * 2), None);
                assert_eq!(graph.index_for_position(target, slot * 2), Some(i));
                let child = &graph.vertices[i as usize];
                assert_eq!(child.incoming_edges_from_parent(parent), 0);
                assert_eq!(child.incoming_edges_from_parent(target), 1);
            }
        }
    }

    // ref: <https://github.com/harfbuzz/harfbuzz/commit/a73ddb8d25690e629f4c229a155a6e035f745e3f>
    #[test]
    fn test_subgraph_searches_skip_virtual_links() {
        // Two subtables behind 32-bit links share a ligature, which has a virtual link
        // to the coverage of each of them, as the subsetter's deduplication produces.
        //
        // root -32-> s1, s2
        // s1 -16-> cov1, lig
        // s2 -16-> cov2, lig
        // lig -virtual-> cov1, cov2
        // cov2 -32-> ext
        //
        // cov2 and ext are not part of s1's subgraph: no offset in it points to them.
        // The searches run for each subtable must not walk lig's virtual links.
        let mut s = Serializer::new(1000).unwrap();
        s.start_serialize().unwrap();
        let ext = add_object(&mut s, b"ext", 3, false);
        let cov1 = add_object(&mut s, b"cv1", 3, false);

        start_object(&mut s, b"cv2", 3);
        add_wide_offset(&mut s, ext);
        let cov2 = s.pop_pack(false).unwrap();

        start_object(&mut s, b"lig", 3);
        add_virtual_offset(&mut s, cov1);
        add_virtual_offset(&mut s, cov2);
        let lig = s.pop_pack(false).unwrap();

        start_object(&mut s, b"s1", 2);
        add_offset(&mut s, cov1);
        add_offset(&mut s, lig);
        let s1 = s.pop_pack(false).unwrap();

        start_object(&mut s, b"s2", 2);
        add_offset(&mut s, cov2);
        add_offset(&mut s, lig);
        let s2 = s.pop_pack(false).unwrap();

        start_object(&mut s, b"root", 4);
        add_wide_offset(&mut s, s1);
        add_wide_offset(&mut s, s2);
        s.pop_pack(false).unwrap();
        s.end_serialize();

        let mut graph = Graph::from_serializer(s).unwrap();
        assert_eq!(graph.vertices[lig as usize].virtual_links.len(), 2);

        let mut roots = IntSet::empty();
        let mut queue = Vec::new();
        let mut walked_links = 0;
        Graph::find_32bit_roots(
            &graph.vertices,
            s1,
            &mut roots,
            &mut queue,
            &mut walked_links,
        )
        .unwrap();
        assert!(roots.is_empty());

        let mut visited = IntSet::empty();
        let size = graph
            .find_subgraph_size(s1, &mut visited, &mut queue, u16::MAX)
            .unwrap();
        assert_eq!(
            size,
            graph.vertices[s1 as usize].table_size()
                + graph.vertices[cov1 as usize].table_size()
                + graph.vertices[lig as usize].table_size()
        );
        assert_eq!(visited.len(), 3);
        assert!(!visited.contains(cov2));
    }

    // ref: <https://github.com/harfbuzz/harfbuzz/commit/4cf1474dfa5ca73c985cb246d95d8214dac4e978>
    #[test]
    fn test_modified_distance_uses_full_45_bit_range() {
        let old_max = 0x7FF_FFFF_FFFF_u64;
        let max_dist = (i64::MAX >> 18) as u64;
        let order = 0x3FFFF_u32;

        let make = |distance: u64| Vertex {
            distance,
            ..Default::default()
        };

        // Distances above the old 43-bit clamp stay distinct up to 2^45 - 1,
        // covering 32-bit link weights across all MAX_SPACES spaces.
        assert!(make(old_max).modified_distance(order) < make(old_max + 1).modified_distance(0));
        let space_a = (1_u64 << 32) * (MAX_SPACES as u64 - 1);
        let space_b = (1_u64 << 32) * (MAX_SPACES as u64);
        assert!(make(space_a).modified_distance(order) < make(space_b).modified_distance(0));
        assert!(make(max_dist - 1).modified_distance(order) < make(max_dist).modified_distance(0));

        // Values at and above the 45-bit limit clamp to i64::MAX without
        // overflowing into the sign bit.
        assert_eq!(make(max_dist).modified_distance(order), i64::MAX);
        assert_eq!(make(max_dist + 1).modified_distance(order), i64::MAX);
        assert_eq!(make(i64::MAX as u64).modified_distance(order), i64::MAX);
    }

    // ref: <https://github.com/harfbuzz/harfbuzz/commit/7eac03d53c432945c28addc2e162e405e2071e6f>
    #[test]
    fn test_invalid_virtual_link_rejected_by_from_serializer() {
        let mut s = Serializer::new(100).unwrap();
        s.start_serialize().unwrap();
        start_object(&mut s, b"ab", 2);
        add_virtual_offset(&mut s, ObjIdx::MAX);
        s.pop_pack(false).unwrap();
        s.end_serialize();

        assert!(matches!(
            Graph::from_serializer(s),
            Err(RepackError::GraphErrorInvalidObjIndex)
        ));
    }

    // ref: <https://github.com/harfbuzz/harfbuzz/commit/7eac03d53c432945c28addc2e162e405e2071e6f>
    #[test]
    fn test_invalid_link_objidx() {
        let make_graph = || {
            let mut s = Serializer::new(100).unwrap();
            populate_serializer_complex_2(&mut s);
            Graph::from_serializer(s).unwrap()
        };

        // update_distances rejects an out-of-bounds link and leaves distance_invalid set.
        let mut graph = make_graph();
        let root = graph.root_idx();
        graph.vertices[root as usize]
            .real_links
            .iter_mut()
            .next()
            .unwrap()
            .update_obj_idx(ObjIdx::MAX);
        assert!(matches!(
            graph.sort_shortest_distance(),
            Err(RepackError::GraphErrorInvalidObjIndex)
        ));
        assert!(graph.distance_invalid);

        // sort_shortest_distance rejects an out-of-bounds link even when caches are clean.
        let mut graph = make_graph();
        graph.sort_shortest_distance().unwrap();
        let root = graph.root_idx();
        let orig_ordering = graph.ordering.clone();
        graph.vertices[root as usize]
            .real_links
            .iter_mut()
            .next()
            .unwrap()
            .update_obj_idx(ObjIdx::MAX);
        assert!(matches!(
            graph.sort_shortest_distance(),
            Err(RepackError::GraphErrorInvalidObjIndex)
        ));
        assert_eq!(graph.ordering, orig_ordering);

        // traverse_directed_bfs rejects an out-of-bounds link before calling visit_edge.
        let mut subgraph = IntSet::empty();
        let mut queue = Vec::new();
        assert!(matches!(
            graph.find_subgraph_nodes(root, &mut subgraph, &mut queue),
            Err(RepackError::GraphErrorInvalidObjIndex)
        ));
        assert!(!subgraph.contains(ObjIdx::MAX));
    }

    // ref: <https://github.com/harfbuzz/harfbuzz/commit/7eac03d53c432945c28addc2e162e405e2071e6f>
    #[test]
    fn test_invalid_link_add_and_distribute() {
        let mut s = Serializer::new(100).unwrap();
        populate_serializer_complex_2(&mut s);
        let mut graph = Graph::from_serializer(s).unwrap();

        let orig_links = graph.vertices[0].real_links.len();
        assert!(matches!(
            graph.add_parent_child_link(0, ObjIdx::MAX, LinkWidth::Two, 0, false),
            Err(RepackError::GraphErrorInvalidObjIndex)
        ));
        assert_eq!(graph.vertices[0].real_links.len(), orig_links);
        assert!(matches!(
            graph.add_parent_child_link(ObjIdx::MAX, 0, LinkWidth::Two, 0, false),
            Err(RepackError::GraphErrorInvalidObjIndex)
        ));

        let root = graph.root_idx();
        let first_pos = graph.vertices[root as usize].real_links()[0].position();
        assert!(matches!(
            graph.distribute_children(root, 2, |pos| (pos == first_pos)
                .then_some((ObjIdx::MAX, 0))),
            Err(RepackError::GraphErrorInvalidObjIndex)
        ));

        // Moving a poisoned link does not leave a dangling link on the new parent.
        let target = 0;
        let target_links = graph.vertices[target as usize].real_links.len();
        let next_link = graph.vertices[root as usize]
            .real_links
            .iter_mut()
            .next()
            .unwrap();
        let next_pos = next_link.position();
        next_link.update_obj_idx(ObjIdx::MAX);
        assert!(matches!(
            graph.distribute_children(root, 2, |pos| (pos == next_pos).then_some((target, 0))),
            Err(RepackError::GraphErrorInvalidObjIndex)
        ));
        assert_eq!(
            graph.vertices[target as usize].real_links.len(),
            target_links
        );
    }

    // ref: <https://github.com/harfbuzz/harfbuzz/commit/91c449a64a6924afd2aee4d3eb0b80c8c7d9ad07>
    #[test]
    fn test_find_root_and_space_iterative() {
        let empty = Graph::default();
        assert!(matches!(
            empty.find_root_and_space(0),
            Err(RepackError::GraphErrorInvalidObjIndex)
        ));

        // 1-node self-loop vs out-of-bounds parent.
        let mut single = Graph::default();
        single.vertices.push(Vertex::default());
        single.vertices[0].add_parent(0, false);
        assert!(matches!(
            single.find_root_and_space(0),
            Err(RepackError::GraphErrorCycleDetected)
        ));
        single.vertices[0].reset_parents();
        single.vertices[0].add_parent(ObjIdx::MAX, false);
        assert!(matches!(
            single.find_root_and_space(0),
            Err(RepackError::GraphErrorInvalidObjIndex)
        ));

        // 2-node cycle.
        let mut cycle = Graph::default();
        cycle.vertices.push(Vertex::default());
        cycle.vertices.push(Vertex::default());
        cycle.vertices[0].add_parent(1, false);
        cycle.vertices[1].add_parent(0, false);
        assert!(matches!(
            cycle.find_root_and_space(0),
            Err(RepackError::GraphErrorCycleDetected)
        ));

        // Deep chain that would overflow a recursive walk in debug builds.
        let depth = 100_000_usize;
        let mut deep = Graph::default();
        deep.vertices.resize_with(depth, Vertex::default);
        for i in 1..depth {
            deep.vertices[i].add_parent((i - 1) as ObjIdx, false);
        }
        let leaf = (depth - 1) as ObjIdx;
        assert_eq!(deep.find_root_and_space(leaf).unwrap(), (0, 0));
        deep.vertices[50_000].space = 3;
        assert_eq!(deep.find_root_and_space(leaf).unwrap(), (3, 50_000));
    }

    #[test]
    fn test_unshared_child_real_incoming_edges() {
        // Same-parent duplicate real links (e.g. MarkArray == BaseArray or Coverage == ClassDef1)
        // must be unshared before mutation.
        let mut s = Serializer::new(128).unwrap();
        s.start_serialize().unwrap();
        let child = add_object(&mut s, b"abcd", 4, false);
        s.push().unwrap();
        add_offset(&mut s, child);
        add_offset(&mut s, child);
        let parent = s.pop_pack(false).unwrap();
        s.end_serialize();

        let mut graph = Graph::from_serializer(s).unwrap();
        graph.update_parents().unwrap();
        assert_eq!(graph.vertices[child as usize].real_incoming_edges(), 2);
        assert!(!graph.vertices[child as usize].has_multiple_parents());

        let copy = graph.unshared_child(parent, child, 0).unwrap();
        assert_ne!(copy, child);
        assert_eq!(graph.index_for_position(parent, 0), Some(copy));
        assert_eq!(graph.index_for_position(parent, 2), Some(child));
        assert_eq!(graph.vertices[copy as usize].real_incoming_edges(), 1);
        assert_eq!(graph.vertices[child as usize].real_incoming_edges(), 1);

        graph.update_vertex_data(copy, b"wxyz").unwrap();
        assert_eq!(graph.vertex_data(copy), Some(b"wxyz".as_slice()));
        assert_eq!(graph.vertex_data(child), Some(b"abcd".as_slice()));

        // Remaining single real link is no longer shared.
        assert_eq!(graph.unshared_child(parent, child, 2).unwrap(), child);

        // Virtual incoming links (from another parent or the same parent) do not trigger a copy.
        let mut s = Serializer::new(128).unwrap();
        s.start_serialize().unwrap();
        let child = add_object(&mut s, b"abcd", 4, false);
        s.push().unwrap();
        s.embed_bytes(b"vv").unwrap();
        s.add_virtual_link(child).unwrap();
        let vparent = s.pop_pack(false).unwrap();
        s.push().unwrap();
        add_offset(&mut s, child);
        add_offset(&mut s, vparent);
        s.add_virtual_link(child).unwrap();
        let parent = s.pop_pack(false).unwrap();
        s.end_serialize();

        let mut graph = Graph::from_serializer(s).unwrap();
        graph.update_parents().unwrap();
        assert_eq!(graph.vertices[child as usize].incoming_edges(), 3);
        assert_eq!(graph.vertices[child as usize].real_incoming_edges(), 1);
        assert!(graph.vertices[child as usize].has_multiple_parents());
        assert_eq!(graph.unshared_child(parent, child, 0).unwrap(), child);

        // Removing virtual edges preserves real_incoming_edges and clears incoming_virtual_edges.
        graph.vertices[child as usize].remove_parent(vparent, 1, true);
        assert_eq!(graph.vertices[child as usize].incoming_edges(), 2);
        assert_eq!(graph.vertices[child as usize].incoming_virtual_edges, 1);
        assert_eq!(graph.vertices[child as usize].real_incoming_edges(), 1);
        assert!(!graph.vertices[child as usize].has_multiple_parents());
        graph.vertices[child as usize].remove_parent(parent, 1, true);
        assert_eq!(graph.vertices[child as usize].incoming_edges(), 1);
        assert_eq!(graph.vertices[child as usize].incoming_virtual_edges, 0);
        assert_eq!(graph.vertices[child as usize].real_incoming_edges(), 1);

        // One real parent plus another parent with both real and virtual edges still unshares.
        let mut s = Serializer::new(128).unwrap();
        s.start_serialize().unwrap();
        let child = add_object(&mut s, b"abcd", 4, false);
        s.push().unwrap();
        add_offset(&mut s, child);
        s.add_virtual_link(child).unwrap();
        let mixed = s.pop_pack(false).unwrap();
        s.push().unwrap();
        add_offset(&mut s, child);
        add_offset(&mut s, mixed);
        let parent = s.pop_pack(false).unwrap();
        s.end_serialize();

        let mut graph = Graph::from_serializer(s).unwrap();
        graph.update_parents().unwrap();
        assert_eq!(graph.vertices[child as usize].real_incoming_edges(), 2);
        assert!(graph.vertices[child as usize].has_multiple_parents());
        let copy = graph.unshared_child(parent, child, 0).unwrap();
        assert_ne!(copy, child);
        assert_eq!(graph.vertices[child as usize].real_incoming_edges(), 1);
        assert_eq!(graph.vertices[child as usize].incoming_edges(), 2);

        // Same-parent duplicate real links plus a virtual parent still unshare once.
        let mut s = Serializer::new(128).unwrap();
        s.start_serialize().unwrap();
        let child = add_object(&mut s, b"abcd", 4, false);
        s.push().unwrap();
        s.embed_bytes(b"vv").unwrap();
        s.add_virtual_link(child).unwrap();
        let vparent = s.pop_pack(false).unwrap();
        s.push().unwrap();
        add_offset(&mut s, child);
        add_offset(&mut s, child);
        add_offset(&mut s, vparent);
        let parent = s.pop_pack(false).unwrap();
        s.end_serialize();

        let mut graph = Graph::from_serializer(s).unwrap();
        graph.update_parents().unwrap();
        assert_eq!(graph.vertices[child as usize].incoming_edges(), 3);
        assert_eq!(graph.vertices[child as usize].real_incoming_edges(), 2);
        let copy = graph.unshared_child(parent, child, 0).unwrap();
        assert_ne!(copy, child);
        assert_eq!(graph.vertices[copy as usize].real_incoming_edges(), 1);
        assert_eq!(graph.vertices[child as usize].real_incoming_edges(), 1);
        assert_eq!(graph.vertices[child as usize].incoming_edges(), 2);
        assert_eq!(graph.unshared_child(parent, child, 2).unwrap(), child);

        // Removing the sole virtual parent (Parents::Single) clears incoming_virtual_edges.
        let mut v = Vertex::default();
        v.add_parent(0, true);
        assert_eq!(v.incoming_edges(), 1);
        assert_eq!(v.incoming_virtual_edges, 1);
        assert_eq!(v.real_incoming_edges(), 0);
        v.remove_parent(0, 1, true);
        assert_eq!(v.incoming_edges(), 0);
        assert_eq!(v.incoming_virtual_edges, 0);
        assert_eq!(v.real_incoming_edges(), 0);
    }
}
