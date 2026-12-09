//! Typed address space model.

use std::cmp::Ordering;

use serde_json::{Map, Value};

use crate::path::OscPath;
use crate::types::TypeSignature;
use crate::ws::{is_within, renamed};

/// The `ACCESS` bit mask: bit 0 readable, bit 1 writable. 0 means the node has no value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Access(u8);

impl Access {
    pub const NONE: Access = Access(0);
    pub const READ: Access = Access(1);
    pub const WRITE: Access = Access(2);
    pub const READ_WRITE: Access = Access(3);

    /// Accepts the four values the proposal defines, rejects anything else.
    pub fn from_bits(bits: i64) -> Option<Self> {
        match bits {
            0..=3 => u8::try_from(bits).ok().map(Access),
            _ => None,
        }
    }

    pub fn bits(self) -> u8 {
        self.0
    }

    pub fn readable(self) -> bool {
        self.0 & 1 != 0
    }

    pub fn writable(self) -> bool {
        self.0 & 2 != 0
    }
}

/// One entry of a per argument attribute.
#[derive(Debug, Clone, PartialEq)]
pub enum ArgEntry<T> {
    /// JSON `null`: no value for this argument.
    Null,
    Value(T),
    /// A nested array, matching a `[...]` group in `TYPE`.
    Nested(Vec<ArgEntry<T>>),
    /// Present but not of the expected JSON shape. Kept verbatim.
    Invalid(Value),
}

/// A per argument attribute: `VALUE`, `RANGE`, `EXTENDED_TYPE`, `UNIT` or `CLIPMODE`.
#[derive(Debug, Clone, PartialEq)]
pub enum PerArg<T> {
    /// A JSON array, one entry per top level argument of `TYPE`.
    List(Vec<ArgEntry<T>>),
    /// A single non array value standing for every entry.
    Uniform(ArgEntry<T>),
}

impl<T> PerArg<T> {
    /// The entry for top level argument `index`. A uniform value answers for every index.
    pub fn entry(&self, index: usize) -> Option<&ArgEntry<T>> {
        match self {
            PerArg::List(items) => items.get(index),
            PerArg::Uniform(entry) => Some(entry),
        }
    }

    /// Number of top level entries, `None` when uniform.
    pub fn len(&self) -> Option<usize> {
        match self {
            PerArg::List(items) => Some(items.len()),
            PerArg::Uniform(_) => None,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == Some(0)
    }
}

/// One `RANGE` entry.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Range {
    pub min: Option<Value>,
    pub max: Option<Value>,
    pub vals: Option<Vec<Value>>,
    /// Keys other than `MIN`, `MAX`, `VALS`, kept verbatim.
    pub extra: Map<String, Value>,
}

/// One `CLIPMODE` entry. Descriptive only: it says how the server clips, the client never acts on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipMode {
    None,
    Low,
    High,
    Both,
    Other(String),
}

impl ClipMode {
    pub fn parse(s: &str) -> Self {
        match s {
            "none" => Self::None,
            "low" => Self::Low,
            "high" => Self::High,
            "both" => Self::Both,
            other => Self::Other(other.to_owned()),
        }
    }
}

/// Colour component names from `EXTENDED_TYPE`. The proposal uses both `color.rgb.*`
/// (`extended_types.md`) and `color.rgba.*` (its README example); both are accepted.
pub fn rgba_color_component(extended_type: &str) -> Option<char> {
    let component = extended_type
        .strip_prefix("color.rgba.")
        .or_else(|| extended_type.strip_prefix("color.rgb."))?;
    let mut chars = component.chars();
    match (chars.next(), chars.next()) {
        (Some(c @ ('r' | 'g' | 'b' | 'a')), None) => Some(c),
        _ => None,
    }
}

/// Parses an `r` value, `#RRGGBBAA`, into its four bytes.
pub fn parse_rgba_hex(s: &str) -> Option<[u8; 4]> {
    let hex = s.strip_prefix('#')?;
    if hex.len() != 8 || !hex.is_ascii() {
        return None;
    }
    let mut out = [0u8; 4];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(hex.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(out)
}

/// One node of an address space document.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Node {
    /// `FULL_PATH` as received, or derived from the parent when the server omitted it.
    pub full_path: String,
    /// `full_path` as a valid OSC address, `None` when it is not one. Such a node is shown but
    /// cannot be sent to.
    pub path: Option<OscPath>,
    /// `CONTENTS`, children sorted by name.
    pub contents: Option<Vec<(String, Node)>>,
    /// `TYPE` as received.
    pub type_raw: Option<String>,
    /// `TYPE` parsed, `None` when absent or unparsable.
    pub signature: Option<TypeSignature>,
    pub value: Option<PerArg<Value>>,
    pub range: Option<PerArg<Range>>,
    pub extended_type: Option<PerArg<String>>,
    pub unit: Option<PerArg<String>>,
    pub clipmode: Option<PerArg<ClipMode>>,
    pub access: Option<Access>,
    pub description: Option<String>,
    pub tags: Option<Vec<String>>,
    pub critical: Option<bool>,
    /// `OVERLOADS`, each parsed as a node without `CONTENTS` and without nested overloads.
    pub overloads: Option<Vec<Node>>,
    /// Unknown keys, and known keys whose value had the wrong JSON type, kept verbatim.
    pub extra: Map<String, Value>,
}

impl Node {
    /// A node with `CONTENTS`.
    pub fn is_container(&self) -> bool {
        self.contents.is_some()
    }

    /// A node without `CONTENTS` is a method, even without `TYPE`. A node with both `CONTENTS`
    /// and `TYPE` is a container and a method, as VVOSCQueryProtocol servers publish.
    pub fn is_method(&self) -> bool {
        self.contents.is_none() || self.type_raw.is_some()
    }

    /// The access the client must assume. `ACCESS` when present. When absent, write is allowed,
    /// and read is allowed only if the server lists `VALUE` as supported in `EXTENSIONS`.
    pub fn effective_access(&self, value_supported: bool) -> Access {
        match self.access {
            Some(access) => access,
            None if value_supported => Access::READ_WRITE,
            None => Access::WRITE,
        }
    }

    pub fn children(&self) -> impl Iterator<Item = &Node> {
        self.contents.iter().flatten().map(|(_, node)| node)
    }

    /// Finds a descendant by its full path string.
    pub fn find(&self, full_path: &str) -> Option<&Node> {
        let mut stack = vec![self];
        while let Some(node) = stack.pop() {
            if node.full_path == full_path {
                return Some(node);
            }
            stack.extend(node.children());
        }
        None
    }

    /// Number of nodes in this subtree, this node included.
    pub fn count(&self) -> usize {
        let mut stack = vec![self];
        let mut n = 0;
        while let Some(node) = stack.pop() {
            n += 1;
            stack.extend(node.children());
        }
        n
    }

    /// The node at `full_path`, this node standing for `/`. Each name of the path is looked up
    /// in `CONTENTS` by binary search, which its order by name allows: a lookup costs the depth
    /// of the path, not the size of the tree. `None` when a name on the way is missing.
    pub fn at(&self, full_path: &str) -> Option<&Node> {
        let mut node = self;
        for name in names(full_path) {
            let children = node.contents.as_ref()?;
            let i = search(children, name).ok()?;
            node = &children[i].1;
        }
        Some(node)
    }

    /// [`Node::at`], mutable.
    pub fn at_mut(&mut self, full_path: &str) -> Option<&mut Node> {
        let mut node = self;
        for name in names(full_path) {
            let children = node.contents.as_mut()?;
            let i = search(children, name).ok()?;
            node = &mut children[i].1;
        }
        Some(node)
    }

    /// Takes the node at `full_path` out of this tree, its subtree with it, this node standing
    /// for `/`. `None` for `/` itself, and when no node is there.
    pub fn remove(&mut self, full_path: &str) -> Option<Node> {
        let (parent, name) = split_last(full_path)?;
        let children = self.at_mut(parent)?.contents.as_mut()?;
        let i = search(children, name).ok()?;
        Some(children.remove(i).1)
    }

    /// Puts `node` at `full_path`, under its parent and in the order of names, this node
    /// standing for `/`, and returns the node it replaced there, if there was one. `Err` gives
    /// `node` back, boxed, when its parent is not in this tree, and for `/`. A parent that was
    /// a method only becomes a container.
    pub fn insert(&mut self, full_path: &str, node: Node) -> Result<Option<Node>, Box<Node>> {
        let Some((parent, name)) = split_last(full_path) else {
            return Err(Box::new(node));
        };
        let Some(parent) = self.at_mut(parent) else {
            return Err(Box::new(node));
        };
        let children = parent.contents.get_or_insert_with(Vec::new);
        match search(children, name) {
            Ok(i) => Ok(Some(std::mem::replace(&mut children[i].1, node))),
            Err(i) => {
                children.insert(i, (name.to_owned(), node));
                Ok(None)
            }
        }
    }

    /// Applies a server's `PATH_RENAMED` to this tree, this node standing for `/`: the node at
    /// `old` moves to `new` with its subtree, every full path in it rewritten, and takes its
    /// place among its new siblings in the order of names. Nothing is read: a rename moves a
    /// node, it does not change what the node holds, so the tree that results is the one a
    /// full read would give, provided this tree was the server's before the rename.
    pub fn rename(&mut self, old: &str, new: &str) -> Renamed {
        if old == new
            || split_last(old).is_none()
            || split_last(new).is_none()
            || is_within(new, old)
        {
            return Renamed::Invalid;
        }
        if let Some(done) = self.rename_among_siblings(old, new) {
            return done;
        }
        let Some(mut node) = self.remove(old) else {
            return Renamed::UnknownOld;
        };
        rebase(&mut node, old, new);
        match self.insert(new, node) {
            Ok(None) => Renamed::Moved,
            Ok(Some(_)) => Renamed::Replaced,
            Err(_) => Renamed::UnknownParent,
        }
    }

    /// [`Node::rename`] within one parent, to a name no sibling holds: every rename of a server
    /// that numbers its children, a track inserted renaming each one after it. The node turns
    /// around among the siblings between its two places, where taking it out and putting it
    /// back would shift every sibling after it twice. `None` for any other case.
    fn rename_among_siblings(&mut self, old: &str, new: &str) -> Option<Renamed> {
        let (parent, from) = split_last(old)?;
        let (new_parent, to) = split_last(new)?;
        if parent != new_parent {
            return None;
        }
        let children = self.at_mut(parent)?.contents.as_mut()?;
        let i = search(children, from).ok()?;
        // A name taken is the general case, which says the node there was replaced.
        let Err(at) = search(children, to) else {
            return None;
        };
        // `at` counts the node itself when it lies before.
        let target = if at > i { at - 1 } else { at };
        match target.cmp(&i) {
            Ordering::Less => children[target..=i].rotate_right(1),
            Ordering::Greater => children[i..=target].rotate_left(1),
            Ordering::Equal => {}
        }
        let (name, node) = &mut children[target];
        to.clone_into(name);
        rebase(node, old, new);
        Some(Renamed::Moved)
    }
}

/// What [`Node::rename`] did with a `PATH_RENAMED`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Renamed {
    /// The node moved with its subtree, to a path this tree held nothing at.
    Moved,
    /// The node moved, and replaced a node this tree still held at the new path. A server
    /// renames only to a free name, so this tree and the server's had parted before.
    Replaced,
    /// This tree has nothing at the old path: nothing moved.
    UnknownOld,
    /// The node left the old path, and the new path's parent is not in this tree: the node has
    /// left this tree.
    UnknownParent,
    /// Nothing to apply: the root, a path renamed to itself, or a path moved into its own
    /// subtree.
    Invalid,
}

/// The names of a full path, `/` having none.
fn names(full_path: &str) -> impl Iterator<Item = &str> {
    full_path.split('/').filter(|n| !n.is_empty())
}

/// A full path's parent and last name, `None` for `/`.
fn split_last(full_path: &str) -> Option<(&str, &str)> {
    let (parent, name) = full_path.trim_end_matches('/').rsplit_once('/')?;
    if name.is_empty() {
        return None;
    }
    Some((if parent.is_empty() { "/" } else { parent }, name))
}

/// The index of `name` among children in the order of names, or where it would go. Children
/// out of that order, which no parsed document has, are still found, by a scan.
fn search(children: &[(String, Node)], name: &str) -> Result<usize, usize> {
    match children.binary_search_by(|(n, _)| n.as_str().cmp(name)) {
        Ok(i) => Ok(i),
        Err(i) => children.iter().position(|(n, _)| n == name).ok_or(i),
    }
}

/// Rewrites the full paths of `node` and of its subtree, overloads included, from below `old`
/// to below `new`. Without recursion: the depth of a tree costs no stack.
fn rebase(node: &mut Node, old: &str, new: &str) {
    let mut stack = vec![node];
    while let Some(n) = stack.pop() {
        move_path(n, old, new);
        for o in n.overloads.iter_mut().flatten() {
            move_path(o, old, new);
        }
        stack.extend(n.contents.iter_mut().flatten().map(|(_, c)| c));
    }
}

fn move_path(n: &mut Node, old: &str, new: &str) {
    if let Some(p) = renamed(&n.full_path, old, new) {
        n.path = OscPath::parse(&p).ok();
        n.full_path = p;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_bits() {
        assert!(!Access::NONE.readable() && !Access::NONE.writable());
        assert!(Access::READ.readable() && !Access::READ.writable());
        assert!(!Access::WRITE.readable() && Access::WRITE.writable());
        assert!(Access::READ_WRITE.readable() && Access::READ_WRITE.writable());
        assert_eq!(Access::from_bits(4), None);
        assert_eq!(Access::from_bits(-1), None);
    }

    #[test]
    fn absent_access_depends_on_value_extension() {
        let node = Node::default();
        assert_eq!(node.effective_access(true), Access::READ_WRITE);
        assert_eq!(node.effective_access(false), Access::WRITE);
        let node = Node {
            access: Some(Access::READ),
            ..Node::default()
        };
        assert_eq!(node.effective_access(false), Access::READ);
    }

    #[test]
    fn color_spellings() {
        assert_eq!(rgba_color_component("color.rgb.r"), Some('r'));
        assert_eq!(rgba_color_component("color.rgba.a"), Some('a'));
        assert_eq!(rgba_color_component("color.hsv.h"), None);
        assert_eq!(rgba_color_component("color.rgba.rg"), None);
    }

    #[test]
    fn rgba_hex() {
        assert_eq!(parse_rgba_hex("#FA6432FF"), Some([250, 100, 50, 255]));
        assert_eq!(parse_rgba_hex("#0000FF00"), Some([0, 0, 255, 0]));
        assert_eq!(parse_rgba_hex("FA6432FF"), None);
        assert_eq!(parse_rgba_hex("#FA6432"), None);
        assert_eq!(parse_rgba_hex("#\u{e9}\u{e9}\u{e9}\u{e9}"), None);
    }

    /// The tree a full read of `json` gives.
    fn read(json: &str) -> Node {
        crate::document::parse_document(json.as_bytes())
            .unwrap()
            .root
    }

    #[test]
    fn a_rename_moves_the_node_and_its_subtree() {
        let mut t = read(
            r#"{"FULL_PATH":"/","CONTENTS":{
                "a":{"FULL_PATH":"/a","CONTENTS":{
                    "x":{"FULL_PATH":"/a/x","CONTENTS":{
                        "v":{"FULL_PATH":"/a/x/v","TYPE":"f","VALUE":[0.5]}}},
                    "y":{"FULL_PATH":"/a/y","TYPE":"i","VALUE":[1]}}},
                "b":{"FULL_PATH":"/b","TYPE":"i","VALUE":[2]}}}"#,
        );
        assert_eq!(t.rename("/a/x", "/a/z"), Renamed::Moved);
        let within = r#"{"FULL_PATH":"/","CONTENTS":{
            "a":{"FULL_PATH":"/a","CONTENTS":{
                "y":{"FULL_PATH":"/a/y","TYPE":"i","VALUE":[1]},
                "z":{"FULL_PATH":"/a/z","CONTENTS":{
                    "v":{"FULL_PATH":"/a/z/v","TYPE":"f","VALUE":[0.5]}}}}},
            "b":{"FULL_PATH":"/b","TYPE":"i","VALUE":[2]}}}"#;
        assert_eq!(t, read(within));
        let v = t.at("/a/z/v").unwrap();
        assert_eq!(v.path, OscPath::parse("/a/z/v").ok());
        // To another parent.
        assert_eq!(t.rename("/a/z", "/c"), Renamed::Moved);
        let across = r#"{"FULL_PATH":"/","CONTENTS":{
            "a":{"FULL_PATH":"/a","CONTENTS":{
                "y":{"FULL_PATH":"/a/y","TYPE":"i","VALUE":[1]}}},
            "b":{"FULL_PATH":"/b","TYPE":"i","VALUE":[2]},
            "c":{"FULL_PATH":"/c","CONTENTS":{
                "v":{"FULL_PATH":"/c/v","TYPE":"f","VALUE":[0.5]}}}}}"#;
        assert_eq!(t, read(across));
    }

    /// `/tracks/1` to `/tracks/n` holding the tracks `ids` in that order. Each carries its
    /// identity in a value two levels down, so that a track moved to the wrong place shows.
    fn tracks(ids: &[usize]) -> String {
        let tracks: Vec<String> = ids
            .iter()
            .enumerate()
            .map(|(i, id)| {
                let n = i + 1;
                let p = format!("/tracks/{n}");
                format!(
                    r#""{n}":{{"FULL_PATH":"{p}","CONTENTS":{{"id":{{"FULL_PATH":"{p}/id","TYPE":"i","VALUE":[{id}]}},"fx":{{"FULL_PATH":"{p}/fx","CONTENTS":{{"gain":{{"FULL_PATH":"{p}/fx/gain","TYPE":"f","VALUE":[{id}.5]}}}}}}}}}}"#
                )
            })
            .collect();
        let tracks = tracks.join(",");
        format!(
            r#"{{"FULL_PATH":"/","CONTENTS":{{"tracks":{{"FULL_PATH":"/tracks","CONTENTS":{{{tracks}}}}}}}}}"#
        )
    }

    /// A track inserted at position 2 of 2 240 then removed, announced as a server that numbers
    /// its tracks announces it, the REAPER server of PRISM among them: 2 239 renames each way,
    /// in the order it sends them, each to a name free at that moment. The tree they leave is,
    /// at each end, the one a full read gives.
    #[test]
    fn a_cascade_in_the_order_a_server_sends_it_ends_as_a_full_read() {
        const N: usize = 2240;
        let before: Vec<usize> = (1..=N).collect();
        let mut t = read(&tracks(&before));
        // Inserted at 2: from the last to the second, each to the next number; then the new one.
        for k in (2..=N).rev() {
            let (old, new) = (format!("/tracks/{k}"), format!("/tracks/{}", k + 1));
            assert_eq!(t.rename(&old, &new), Renamed::Moved, "{old} to {new}");
        }
        let mut with = before.clone();
        with.insert(1, N + 1000);
        let full = read(&tracks(&with));
        let added = full.at("/tracks/2").unwrap().clone();
        assert_eq!(t.insert("/tracks/2", added), Ok(None));
        assert!(t == full, "after the insertion");
        // Removed: the second taken out, then from the third to the last, each to the number
        // before it.
        assert!(t.remove("/tracks/2").is_some());
        for k in 3..=N + 1 {
            let (old, new) = (format!("/tracks/{k}"), format!("/tracks/{}", k - 1));
            assert_eq!(t.rename(&old, &new), Renamed::Moved, "{old} to {new}");
        }
        assert!(t == read(&tracks(&before)), "after the removal");
    }

    #[test]
    fn what_cannot_be_applied_is_said() {
        let doc = r#"{"FULL_PATH":"/","CONTENTS":{"a":{"FULL_PATH":"/a","CONTENTS":{
            "x":{"FULL_PATH":"/a/x","TYPE":"i","VALUE":[1]},
            "y":{"FULL_PATH":"/a/y","TYPE":"i","VALUE":[2]}}}}}"#;
        let mut t = read(doc);
        for (old, new) in [
            ("/", "/b"),
            ("/a", "/"),
            ("/a/x", "/a/x"),
            ("/a", "/a/x/below"),
        ] {
            assert_eq!(t.rename(old, new), Renamed::Invalid, "{old} to {new}");
        }
        assert_eq!(t.rename("/a/never", "/a/z"), Renamed::UnknownOld);
        assert_eq!(t, read(doc), "nothing moved");
        // A name taken: this tree had parted from the server's, and the node moved replaces
        // what was there.
        assert_eq!(t.rename("/a/x", "/a/y"), Renamed::Replaced);
        let replaced = r#"{"FULL_PATH":"/","CONTENTS":{"a":{"FULL_PATH":"/a","CONTENTS":{
            "y":{"FULL_PATH":"/a/y","TYPE":"i","VALUE":[1]}}}}}"#;
        assert_eq!(t, read(replaced));
        // To a parent this tree does not hold: the node leaves it.
        assert_eq!(t.rename("/a/y", "/not/loaded/y"), Renamed::UnknownParent);
        let left = r#"{"FULL_PATH":"/","CONTENTS":{"a":{"FULL_PATH":"/a","CONTENTS":{}}}}"#;
        assert_eq!(t, read(left));
    }

    #[test]
    fn uniform_answers_every_index() {
        let p: PerArg<String> = PerArg::Uniform(ArgEntry::Value("m".into()));
        assert_eq!(p.entry(7), Some(&ArgEntry::Value("m".into())));
        assert_eq!(p.len(), None);
    }
}
