//! Applies revision-2 sections (`safe_cex_engine::store_frame_wire::delta` writes
//! them; the grammar is there) in place to a held tree of the section. Each node
//! keeps its JSON text, so a patch re-formats only what it changed and the
//! section's JSON is the unchanged nodes' text copied around it: the same text
//! the revision-1 section gives. Every count, key and shape is checked, as
//! `NativeSectionState` in wire.mjs checks it; anything else refuses and the kind
//! needs a whole section again.
use super::{
    LINEAR_KEY_SCAN, MAX_DEPTH, PATCH_UNDEFINED, Refused, Span, json_string, number_json,
    text_skip, u32_at,
};
use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher, Hasher};

/// FNV-1a: keys here are short ids and field names, and SipHash's flood
/// resistance buys nothing for one session's own section.
#[derive(Clone, Copy, Default)]
struct FastHash;

struct Fnv(u64);

impl BuildHasher for FastHash {
    type Hasher = Fnv;
    fn build_hasher(&self) -> Fnv {
        Fnv(0xcbf2_9ce4_8422_2325)
    }
}

impl Hasher for Fnv {
    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 = (self.0 ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
        }
    }
    fn finish(&self) -> u64 {
        self.0
    }
}

/// Up to this many additions to a container known distinct are checked by scan.
const LINEAR_ADDITIONS: usize = 4;

/// One flag per child, inline for the usual row or table size.
struct Marks {
    inline: [u64; 4],
    heap: Vec<u64>,
}

impl Marks {
    fn new(size: usize) -> Self {
        let words = size.div_ceil(64);
        Marks {
            inline: [0; 4],
            heap: if words > 4 {
                vec![0; words]
            } else {
                Vec::new()
            },
        }
    }

    fn words(&mut self) -> &mut [u64] {
        if self.heap.is_empty() {
            &mut self.inline
        } else {
            &mut self.heap
        }
    }

    fn get(&mut self, at: usize) -> bool {
        self.words()[at / 64] & (1 << (at % 64)) != 0
    }

    /// Sets the flag; whether it was already set.
    fn set(&mut self, at: usize) -> bool {
        let word = &mut self.words()[at / 64];
        let was = *word & (1 << (at % 64)) != 0;
        *word |= 1 << (at % 64);
        was
    }
}

/// A row's id, kept across the patch of that row without allocating for short ids.
#[derive(Default)]
struct RowId {
    short: [u8; 32],
    len: usize,
    long: Vec<u8>,
}

impl RowId {
    fn copy(&mut self, id: &[u8]) {
        self.len = id.len();
        if id.len() <= self.short.len() {
            self.short[..id.len()].copy_from_slice(id);
        } else {
            self.long = id.to_vec();
        }
    }

    fn get(&self) -> &[u8] {
        if self.len <= self.short.len() {
            &self.short[..self.len]
        } else {
            &self.long
        }
    }
}

pub const REVISION: u16 = 2;
const PATCH: u8 = 8;

/// A kind's section as the client now holds it, and the version patches name.
pub struct Held {
    root: Node,
    pub version: u32,
}

impl Held {
    /// Writes the section's JSON.
    pub fn write_json(&mut self, out: &mut Vec<u8>) {
        self.root.write(out);
    }

    /// `,[code,...path]` per special value, in document order, as the reader writes it.
    pub fn patches(&self, out: &mut Vec<u8>) {
        let mut path = Vec::new();
        self.root.patches(&mut path, out);
    }

    /// The revision-1 payload: u32 length, the value, zero padding to eight bytes.
    pub fn payload(&self) -> Vec<u8> {
        let mut out = vec![0; 4];
        self.root.encode(&mut out);
        let length = (out.len() - 4) as u32;
        out[..4].copy_from_slice(&length.to_le_bytes());
        while !out.len().is_multiple_of(8) {
            out.push(0);
        }
        out
    }
}

enum Node {
    Leaf(Leaf),
    Array(Container<Node>),
    Record(Container<Field>),
}

/// A plain value: its tag and payload as written, then its JSON text.
struct Leaf {
    data: Vec<u8>,
    split: usize,
    special: Option<u8>,
}

struct Container<T> {
    children: Vec<T>,
    /// Empty while a child changed: no container's text is empty.
    json: Vec<u8>,
    /// Special values at or under this node.
    specials: u32,
    /// Children's keys (or row ids) are known distinct; additions and deletions
    /// keep them so, as keyed replacements keep their key. An index patch clears it.
    distinct: bool,
}

struct Field {
    /// The key as written, which is what patches and row ids compare, then its
    /// JSON text and the colon after it.
    data: Vec<u8>,
    split: usize,
    /// Leading bytes the reader drops from the key's text.
    skip: usize,
    node: Node,
}

impl Field {
    fn new(key: &[u8], node: Node) -> Result<Self, Refused> {
        let skip = text_skip(key)?;
        let mut data = Vec::with_capacity(2 * key.len() + 3);
        data.extend_from_slice(key);
        json_string(&mut data, &key[skip..]);
        data.push(b':');
        Ok(Field {
            data,
            split: key.len(),
            skip,
            node,
        })
    }

    fn key(&self) -> &[u8] {
        &self.data[..self.split]
    }

    /// The key as the reader reads it.
    fn text(&self) -> &[u8] {
        &self.data[self.skip..self.split]
    }

    /// `"key":`
    fn json(&self) -> &[u8] {
        &self.data[self.split..]
    }
}

impl Node {
    fn json(&self) -> &[u8] {
        match self {
            Node::Leaf(leaf) => &leaf.data[leaf.split..],
            Node::Array(array) => &array.json,
            Node::Record(record) => &record.json,
        }
    }

    fn specials(&self) -> u32 {
        match self {
            Node::Leaf(leaf) => u32::from(leaf.special.is_some()),
            Node::Array(array) => array.specials,
            Node::Record(record) => record.specials,
        }
    }

    /// Rewrites the text of every container a patch changed.
    fn refresh(&mut self) {
        match self {
            Node::Leaf(_) => {}
            Node::Array(array) => {
                if array.json.is_empty() {
                    let mut json = std::mem::take(&mut array.json);
                    array.specials = write_array(&mut array.children, &mut json);
                    array.json = json;
                }
            }
            Node::Record(record) => {
                if record.json.is_empty() {
                    let mut json = std::mem::take(&mut record.json);
                    record.specials = write_record(&mut record.children, &mut json);
                    record.json = json;
                }
            }
        }
    }

    /// Writes this node's JSON. A changed container writes straight into `out`
    /// and keeps no copy: the root, the only caller, changes with every patch.
    fn write(&mut self, out: &mut Vec<u8>) {
        match self {
            Node::Array(array) if array.json.is_empty() => {
                array.specials = write_array(&mut array.children, out);
            }
            Node::Record(record) if record.json.is_empty() => {
                record.specials = write_record(&mut record.children, out);
            }
            node => out.extend_from_slice(node.json()),
        }
    }

    fn patches<'a>(&'a self, path: &mut Vec<Step<'a>>, out: &mut Vec<u8>) {
        if self.specials() == 0 {
            return;
        }
        match self {
            Node::Leaf(leaf) => {
                out.extend_from_slice(b",[");
                out.push(b'0' + leaf.special.unwrap_or(PATCH_UNDEFINED));
                for step in path.iter() {
                    out.push(b',');
                    match step {
                        Step::Index(index) => out.extend_from_slice(index.to_string().as_bytes()),
                        Step::Key(key) => json_string(out, key),
                    }
                }
                out.push(b']');
            }
            Node::Array(array) => {
                for (index, child) in array.children.iter().enumerate() {
                    path.push(Step::Index(index));
                    child.patches(path, out);
                    path.pop();
                }
            }
            Node::Record(record) => {
                for field in &record.children {
                    path.push(Step::Key(field.text()));
                    field.node.patches(path, out);
                    path.pop();
                }
            }
        }
    }

    fn encode(&self, out: &mut Vec<u8>) {
        match self {
            Node::Leaf(leaf) => out.extend_from_slice(&leaf.data[..leaf.split]),
            Node::Array(array) => {
                out.push(6);
                out.extend_from_slice(&(array.children.len() as u32).to_le_bytes());
                for child in &array.children {
                    child.encode(out);
                }
            }
            Node::Record(record) => {
                out.push(7);
                out.extend_from_slice(&(record.children.len() as u32).to_le_bytes());
                for field in &record.children {
                    out.extend_from_slice(&(field.key().len() as u32).to_le_bytes());
                    out.extend_from_slice(field.key());
                    field.node.encode(out);
                }
            }
        }
    }

    /// A keyed row's `id` text, as written.
    fn row_id(&self) -> Option<&[u8]> {
        let Node::Record(record) = self else {
            return None;
        };
        let field = record.children.iter().find(|field| field.key() == b"id")?;
        match &field.node {
            Node::Leaf(leaf) if leaf.data[0] == 5 => Some(&leaf.data[5..leaf.split]),
            _ => None,
        }
    }
}

/// Writes an array's JSON from its children's; its special values.
fn write_array(children: &mut [Node], out: &mut Vec<u8>) -> u32 {
    let mut specials = 0;
    out.push(b'[');
    for (index, child) in children.iter_mut().enumerate() {
        child.refresh();
        if index > 0 {
            out.push(b',');
        }
        out.extend_from_slice(child.json());
        specials += child.specials();
    }
    out.push(b']');
    specials
}

/// Writes a record's JSON from its fields'; its special values.
fn write_record(fields: &mut [Field], out: &mut Vec<u8>) -> u32 {
    let mut specials = 0;
    out.push(b'{');
    for (index, field) in fields.iter_mut().enumerate() {
        field.node.refresh();
        if index > 0 {
            out.push(b',');
        }
        out.extend_from_slice(field.json());
        out.extend_from_slice(field.node.json());
        specials += field.node.specials();
    }
    out.push(b'}');
    specials
}

enum Step<'a> {
    Index(usize),
    Key(&'a [u8]),
}

/// Applies `section` to `held` and returns the section now held, or refuses.
pub fn apply(frame: &[u8], section: Span, held: Option<Held>) -> Result<Held, Refused> {
    let limit = section.offset + section.length;
    if section.length < 12 {
        return Err(Refused);
    }
    let Some(end) = (section.offset + 4).checked_add(u32_at(frame, section.offset) as usize) else {
        return Err(Refused);
    };
    if end > limit
        || end < section.offset + 12
        || end.div_ceil(8) * 8 != limit
        || frame[end..limit].iter().any(|&byte| byte != 0)
    {
        return Err(Refused);
    }
    let base = u32_at(frame, section.offset + 4);
    let version = u32_at(frame, section.offset + 8);
    if version == 0 {
        return Err(Refused);
    }
    let body = &frame[section.offset + 12..end];
    let mut at = 0;
    let root = if base == 0 {
        build(body, &mut at, 0)?
    } else {
        let mut held = held.ok_or(Refused)?;
        // The same patch decoded again (one frame, two readers) is what it gave before.
        if held.version == version {
            return Ok(held);
        }
        if held.version != base {
            return Err(Refused);
        }
        if body.first() == Some(&PATCH) {
            patch(&mut held.root, body, &mut at, 0)?;
            held.root
        } else {
            build(body, &mut at, 0)?
        }
    };
    if at != body.len() {
        return Err(Refused);
    }
    Ok(Held { root, version })
}

fn take<'a>(bytes: &'a [u8], at: &mut usize, n: usize) -> Result<&'a [u8], Refused> {
    let out = bytes
        .get(*at..at.checked_add(n).ok_or(Refused)?)
        .ok_or(Refused)?;
    *at += n;
    Ok(out)
}

fn count(bytes: &[u8], at: &mut usize) -> Result<u32, Refused> {
    Ok(u32::from_le_bytes(
        take(bytes, at, 4)?.try_into().map_err(|_| Refused)?,
    ))
}

/// Reads one plain value (tags 0..=7) into a node, refusing what the reader refuses.
fn build(bytes: &[u8], at: &mut usize, depth: u32) -> Result<Node, Refused> {
    if depth > MAX_DEPTH {
        return Err(Refused);
    }
    Ok(match bytes.get(*at) {
        Some(0..=5) => {
            let mut leaf = Leaf {
                data: Vec::new(),
                split: 0,
                special: None,
            };
            leaf.read(bytes, at)?;
            Node::Leaf(leaf)
        }
        _ => container_node(bytes, at, depth)?,
    })
}

/// `node` replaced by the plain value at `bytes[*at]`; a leaf keeps its buffer.
fn replace(node: &mut Node, bytes: &[u8], at: &mut usize, depth: u32) -> Result<(), Refused> {
    match (node, bytes.get(*at)) {
        (Node::Leaf(leaf), Some(0..=5)) => leaf.read(bytes, at),
        (node, _) => {
            *node = build(bytes, at, depth)?;
            Ok(())
        }
    }
}

impl Leaf {
    /// Reads a plain value with tag 0..=5 into this leaf's buffer.
    fn read(&mut self, bytes: &[u8], at: &mut usize) -> Result<(), Refused> {
        let start = *at;
        let tag = take(bytes, at, 1)?[0];
        let payload = match tag {
            4 => 8,
            5 => count(bytes, at)? as usize,
            _ => 0,
        };
        take(bytes, at, payload)?;
        let split = *at;
        let data = &mut self.data;
        data.clear();
        data.extend_from_slice(&bytes[start..split]);
        self.split = split - start;
        self.special = None;
        match tag {
            0 => {
                data.extend_from_slice(b"null");
                self.special = Some(PATCH_UNDEFINED);
            }
            1 => data.extend_from_slice(b"null"),
            2 => data.extend_from_slice(b"false"),
            3 => data.extend_from_slice(b"true"),
            4 => {
                let raw: [u8; 8] = bytes[start + 1..split].try_into().map_err(|_| Refused)?;
                self.special = number_json(data, f64::from_le_bytes(raw));
            }
            5 => {
                let text = &bytes[start + 5..split];
                json_string(data, &text[text_skip(text)?..]);
            }
            _ => return Err(Refused),
        }
        Ok(())
    }
}

/// Reads one array or record (tags 6 and 7) into a node.
fn container_node(bytes: &[u8], at: &mut usize, depth: u32) -> Result<Node, Refused> {
    let tag = take(bytes, at, 1)?[0];
    Ok(match tag {
        6 => {
            let n = count(bytes, at)? as usize;
            if n > bytes.len() - *at {
                return Err(Refused);
            }
            let mut children = Vec::with_capacity(n);
            for _ in 0..n {
                children.push(build(bytes, at, depth + 1)?);
            }
            let mut node = Node::Array(Container {
                children,
                json: Vec::new(),
                specials: 0,
                distinct: false,
            });
            node.refresh();
            node
        }
        7 => {
            let n = count(bytes, at)? as usize;
            if n.saturating_mul(5) > bytes.len() - *at {
                return Err(Refused);
            }
            let mut children = Vec::with_capacity(n);
            for _ in 0..n {
                let length = count(bytes, at)? as usize;
                let key = take(bytes, at, length)?;
                let node = build(bytes, at, depth + 1)?;
                children.push(Field::new(key, node)?);
            }
            distinct_keys(&children)?;
            let mut node = Node::Record(Container {
                children,
                json: Vec::new(),
                specials: 0,
                distinct: true,
            });
            node.refresh();
            node
        }
        _ => return Err(Refused),
    })
}

/// The reader refuses a record whose key texts repeat.
fn distinct_keys(fields: &[Field]) -> Result<(), Refused> {
    if fields.len() <= LINEAR_KEY_SCAN {
        for (index, field) in fields.iter().enumerate() {
            if fields[..index]
                .iter()
                .any(|other| other.text() == field.text())
            {
                return Err(Refused);
            }
        }
    } else {
        let mut seen = HashSet::with_capacity_and_hasher(fields.len(), FastHash);
        if !fields.iter().all(|field| seen.insert(field.text())) {
            return Err(Refused);
        }
    }
    Ok(())
}

/// LEB128, at most five bytes, no overlong form.
fn varint(bytes: &[u8], at: &mut usize) -> Result<usize, Refused> {
    let mut n = 0u64;
    for i in 0..5 {
        let byte = take(bytes, at, 1)?[0];
        n |= u64::from(byte & 0x7f) << (7 * i);
        if byte < 0x80 {
            if (i > 0 && byte == 0) || n > u64::from(u32::MAX) {
                return Err(Refused);
            }
            return Ok(n as usize);
        }
    }
    Err(Refused)
}

/// Each key's place in JavaScript property order: canonical array-index keys
/// ascending, then the rest as written (`store_frame_wire::delta::js_positions`).
fn js_positions(keys: &[&[u8]]) -> Vec<usize> {
    let index = |key: &[u8]| -> Option<u64> {
        let canonical = !key.is_empty()
            && key.len() <= 10
            && key.iter().all(u8::is_ascii_digit)
            && (key[0] != b'0' || key.len() == 1);
        let value = std::str::from_utf8(key).ok()?.parse::<u64>().ok()?;
        (canonical && value < u64::from(u32::MAX)).then_some(value)
    };
    let mut order: Vec<usize> = (0..keys.len()).collect();
    order.sort_by_key(|&at| match index(keys[at]) {
        Some(value) => (0, value, 0),
        None => (1, 0, at),
    });
    let mut positions = vec![0; keys.len()];
    for (position, at) in order.into_iter().enumerate() {
        positions[at] = position;
    }
    positions
}

/// A record's fields or an array's elements, patched alike.
trait Child {
    fn node(&self) -> &Node;
    fn node_mut(&mut self) -> &mut Node;
}

impl Child for Node {
    fn node(&self) -> &Node {
        self
    }
    fn node_mut(&mut self) -> &mut Node {
        self
    }
}

impl Child for Field {
    fn node(&self) -> &Node {
        &self.node
    }
    fn node_mut(&mut self) -> &mut Node {
        &mut self.node
    }
}

/// Applies the patch at `patch[*at]` (tag 8) to `node`, in place.
fn patch(node: &mut Node, patch_bytes: &[u8], at: &mut usize, depth: u32) -> Result<(), Refused> {
    if depth > MAX_DEPTH {
        return Err(Refused);
    }
    take(patch_bytes, at, 1)?;
    let shape = take(patch_bytes, at, 1)?[0];
    match (shape, node) {
        (0, Node::Record(record)) => {
            // An old field by its position: JS property order, which moves only
            // canonical array-index keys.
            let by_position: Option<Vec<usize>> = record
                .children
                .iter()
                .any(|field| field.key().first().is_some_and(u8::is_ascii_digit))
                .then(|| {
                    let keys: Vec<&[u8]> = record.children.iter().map(Field::key).collect();
                    let mut by_position = vec![0; keys.len()];
                    for (at, position) in js_positions(&keys).into_iter().enumerate() {
                        by_position[position] = at;
                    }
                    by_position
                });
            container(record, shape, by_position, patch_bytes, at, depth)
        }
        (1 | 2, Node::Array(array)) => container(array, shape, None, patch_bytes, at, depth),
        _ => Err(Refused),
    }
}

/// What patches of a record and of an array share.
trait Keyed: Child + Sized {
    /// The child the patch adds: a record's key from the patch, a row's from its `id`.
    fn added(key: &[u8], node: Node) -> Result<Self, Refused>;
    /// What an addition must not repeat: a record's key text, a keyed row's `id`.
    fn taken(&self, shape: u8) -> Result<&[u8], Refused>;
}

impl Keyed for Node {
    fn added(_: &[u8], node: Node) -> Result<Self, Refused> {
        Ok(node)
    }
    fn taken(&self, _: u8) -> Result<&[u8], Refused> {
        self.row_id().ok_or(Refused)
    }
}

impl Keyed for Field {
    fn added(key: &[u8], node: Node) -> Result<Self, Refused> {
        Field::new(key, node)
    }
    /// The key's text: distinct texts are distinct keys, and the reader also
    /// refuses keys whose texts repeat.
    fn taken(&self, _: u8) -> Result<&[u8], Refused> {
        Ok(self.text())
    }
}

fn container<T: Keyed>(
    container: &mut Container<T>,
    shape: u8,
    by_position: Option<Vec<usize>>,
    bytes: &[u8],
    at: &mut usize,
    depth: u32,
) -> Result<(), Refused> {
    let size = container.children.len();
    let old_at = |position: usize| match &by_position {
        Some(by_position) => by_position.get(position).copied().ok_or(Refused),
        None => (position < size).then_some(position).ok_or(Refused),
    };
    container.json.clear();
    // An index patch may give a row another row's id: distinctness is unknown again.
    if shape == 2 {
        container.distinct = false;
    }
    let mut touched = Marks::new(size);
    // Added children with their entry index, in entry order.
    let mut added: Vec<(usize, T)> = Vec::new();
    let entries = varint(bytes, at)?;
    for entry in 0..entries {
        let reference = varint(bytes, at)?;
        if reference & 1 == 0 {
            let child = old_at(reference >> 1)?;
            if touched.set(child) {
                return Err(Refused);
            }
            let mut id = RowId::default();
            if shape == 1 {
                id.copy(container.children[child].node().row_id().ok_or(Refused)?);
            }
            let node = container.children[child].node_mut();
            if bytes.get(*at) == Some(&PATCH) {
                patch(node, bytes, at, depth + 1)?;
            } else {
                replace(node, bytes, at, depth + 1)?;
            }
            // A keyed row stays under its own id.
            if shape == 1 && node.row_id() != Some(id.get()) {
                return Err(Refused);
            }
        } else {
            let key = match shape {
                0 => take(bytes, at, reference >> 1)?,
                1 if reference == 1 => &[][..],
                _ => return Err(Refused),
            };
            if bytes.get(*at) == Some(&PATCH) {
                return Err(Refused);
            }
            let node = build(bytes, at, depth + 1)?;
            added.push((entry, T::added(key, node)?));
        }
    }
    // An addition takes a key no old child (deleted or not) and no other addition
    // has; old keys (or row ids) must then be distinct too. Replacements keep
    // their key, so checking after them is checking before.
    if !added.is_empty() {
        if container.distinct && added.len() <= LINEAR_ADDITIONS {
            for (index, (_, child)) in added.iter().enumerate() {
                let key = child.taken(shape)?;
                for other in container
                    .children
                    .iter()
                    .chain(added[..index].iter().map(|(_, child)| child))
                {
                    if other.taken(shape)? == key {
                        return Err(Refused);
                    }
                }
            }
        } else {
            let mut taken = HashSet::with_capacity_and_hasher(size + added.len(), FastHash);
            for child in container
                .children
                .iter()
                .chain(added.iter().map(|(_, child)| child))
            {
                if !taken.insert(child.taken(shape)?) {
                    return Err(Refused);
                }
            }
        }
        container.distinct = true;
    }
    let deletes = varint(bytes, at)?;
    let mut deleted = Marks::new(size);
    for _ in 0..deletes {
        let child = old_at(varint(bytes, at)?)?;
        if shape == 2 || touched.get(child) || deleted.set(child) {
            return Err(Refused);
        }
    }
    let declared = varint(bytes, at)?;
    if declared == 0 {
        if deletes > 0 {
            let mut child = 0;
            container.children.retain(|_| {
                child += 1;
                !deleted.get(child - 1)
            });
        }
        container
            .children
            .extend(added.into_iter().map(|(_, child)| child));
        return Ok(());
    }
    let kept = size - deletes;
    if shape == 2 || declared - 1 != kept + added.len() {
        return Err(Refused);
    }
    let mut old: Vec<Option<T>> = container.children.drain(..).map(Some).collect();
    let mut fresh: HashMap<usize, T> = added.into_iter().collect();
    for _ in 1..declared {
        let reference = varint(bytes, at)?;
        let child = if reference & 1 == 0 {
            let child = old_at(reference >> 1)?;
            if deleted.get(child) {
                return Err(Refused);
            }
            old[child].take()
        } else {
            fresh.remove(&(reference >> 1))
        };
        container.children.push(child.ok_or(Refused)?);
    }
    Ok(())
}
