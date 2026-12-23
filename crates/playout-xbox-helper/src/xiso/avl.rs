//! The directory trees of an image being written: XDVDFS stores each directory as a binary tree balanced
//! the way extract-xiso balances it, and a rebuilt image only matches the original tool's byte for byte when
//! the same insertions give the same rotations.

use std::cmp::Ordering;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Skew {
    None,
    Left,
    Right,
}

/// What an insertion did to the subtree it went into.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Insert {
    /// Inserted, and the subtree is no taller than before.
    Settled,
    /// Inserted, and the subtree grew by one level: the parent has to rebalance.
    Grown,
    /// The name is in the tree already.
    Duplicate,
}

pub struct Node {
    /// The name as stored: Latin-1 bytes.
    pub name: Vec<u8>,
    pub left: Option<usize>,
    pub right: Option<usize>,
    pub skew: Skew,
    pub is_directory: bool,
    /// For a directory: the root of its own tree (`None` while it is empty).
    pub subdirectory: Option<usize>,
    /// Bytes of the file; for a directory the bytes of its table.
    pub file_size: u32,
    pub start_sector: u32,
    /// Offset of the entry inside its directory's table.
    pub offset: u32,
    /// Which source the file's bytes come from (an index the writer hands back to its caller).
    pub payload: usize,
}

/// The order of names in a directory: bytes compared with ASCII letters folded to upper case.
pub fn compare_key(a: &[u8], b: &[u8]) -> Ordering {
    let fold = |c: u8| if c.is_ascii_lowercase() { c - 32 } else { c };
    let mut left = a.iter().map(|&c| fold(c));
    let mut right = b.iter().map(|&c| fold(c));
    loop {
        match (left.next(), right.next()) {
            (Some(x), Some(y)) if x == y => continue,
            (Some(x), Some(y)) => return x.cmp(&y),
            (Some(_), None) => return Ordering::Greater,
            (None, Some(_)) => return Ordering::Less,
            (None, None) => return Ordering::Equal,
        }
    }
}

#[derive(Default)]
pub struct Arena {
    pub nodes: Vec<Node>,
}

impl Arena {
    pub fn add(&mut self, name: Vec<u8>, is_directory: bool, file_size: u32, payload: usize) -> usize {
        self.nodes.push(Node {
            name,
            left: None,
            right: None,
            skew: Skew::None,
            is_directory,
            subdirectory: None,
            file_size,
            start_sector: 0,
            offset: 0,
            payload,
        });
        self.nodes.len() - 1
    }

    /// Inserts `node` into the tree at `root`; returns the tree's (possibly new) root.
    pub fn insert(&mut self, root: Option<usize>, node: usize) -> (usize, Insert) {
        let Some(top) = root else { return (node, Insert::Grown) };
        match compare_key(&self.nodes[node].name, &self.nodes[top].name) {
            Ordering::Less => {
                let (child, result) = self.insert(self.nodes[top].left, node);
                self.nodes[top].left = Some(child);
                if result == Insert::Grown {
                    self.left_grown(top)
                } else {
                    (top, result)
                }
            }
            Ordering::Greater => {
                let (child, result) = self.insert(self.nodes[top].right, node);
                self.nodes[top].right = Some(child);
                if result == Insert::Grown {
                    self.right_grown(top)
                } else {
                    (top, result)
                }
            }
            Ordering::Equal => (top, Insert::Duplicate),
        }
    }

    fn left_grown(&mut self, root: usize) -> (usize, Insert) {
        match self.nodes[root].skew {
            Skew::Left => {
                let Some(left) = self.nodes[root].left else { return (root, Insert::Settled) };
                if self.nodes[left].skew == Skew::Left {
                    self.nodes[root].skew = Skew::None;
                    self.nodes[left].skew = Skew::None;
                    (self.rotate_right(root), Insert::Settled)
                } else {
                    let Some(inner) = self.nodes[left].right else { return (root, Insert::Settled) };
                    let (root_skew, left_skew) = match self.nodes[inner].skew {
                        Skew::Left => (Skew::Right, Skew::None),
                        Skew::Right => (Skew::None, Skew::Left),
                        Skew::None => (Skew::None, Skew::None),
                    };
                    self.nodes[root].skew = root_skew;
                    self.nodes[left].skew = left_skew;
                    self.nodes[inner].skew = Skew::None;
                    let new_left = self.rotate_left(left);
                    self.nodes[root].left = Some(new_left);
                    (self.rotate_right(root), Insert::Settled)
                }
            }
            Skew::Right => {
                self.nodes[root].skew = Skew::None;
                (root, Insert::Settled)
            }
            Skew::None => {
                self.nodes[root].skew = Skew::Left;
                (root, Insert::Grown)
            }
        }
    }

    fn right_grown(&mut self, root: usize) -> (usize, Insert) {
        match self.nodes[root].skew {
            Skew::Left => {
                self.nodes[root].skew = Skew::None;
                (root, Insert::Settled)
            }
            Skew::Right => {
                let Some(right) = self.nodes[root].right else { return (root, Insert::Settled) };
                if self.nodes[right].skew == Skew::Right {
                    self.nodes[root].skew = Skew::None;
                    self.nodes[right].skew = Skew::None;
                    (self.rotate_left(root), Insert::Settled)
                } else {
                    let Some(inner) = self.nodes[right].left else { return (root, Insert::Settled) };
                    let (root_skew, right_skew) = match self.nodes[inner].skew {
                        Skew::Left => (Skew::None, Skew::Right),
                        Skew::Right => (Skew::Left, Skew::None),
                        Skew::None => (Skew::None, Skew::None),
                    };
                    self.nodes[root].skew = root_skew;
                    self.nodes[right].skew = right_skew;
                    self.nodes[inner].skew = Skew::None;
                    let new_right = self.rotate_right(right);
                    self.nodes[root].right = Some(new_right);
                    (self.rotate_left(root), Insert::Settled)
                }
            }
            Skew::None => {
                self.nodes[root].skew = Skew::Right;
                (root, Insert::Grown)
            }
        }
    }

    fn rotate_left(&mut self, root: usize) -> usize {
        let Some(pivot) = self.nodes[root].right else { return root };
        self.nodes[root].right = self.nodes[pivot].left;
        self.nodes[pivot].left = Some(root);
        pivot
    }

    fn rotate_right(&mut self, root: usize) -> usize {
        let Some(pivot) = self.nodes[root].left else { return root };
        self.nodes[root].left = self.nodes[pivot].right;
        self.nodes[pivot].right = Some(root);
        pivot
    }

    /// The tree's nodes, each before its left and then its right subtree: the order tables, files and
    /// subdirectories are laid out in.
    pub fn prefix(&self, root: Option<usize>) -> Vec<usize> {
        let mut out = Vec::new();
        let mut pending: Vec<usize> = root.into_iter().collect();
        while let Some(node) = pending.pop() {
            out.push(node);
            if let Some(right) = self.nodes[node].right {
                pending.push(right);
            }
            if let Some(left) = self.nodes[node].left {
                pending.push(left);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_compare_with_ascii_case_folded() {
        assert_eq!(compare_key(b"abc", b"ABC"), Ordering::Equal);
        assert_eq!(compare_key(b"a", b"ab"), Ordering::Less);
        assert_eq!(compare_key(b"b", b"A"), Ordering::Greater);
        // '_' (0x5F) sorts after the upper-case letters the lower-case ones fold to
        assert_eq!(compare_key(b"a_", b"aa"), Ordering::Greater);
    }

    #[test]
    fn sequential_inserts_stay_balanced() {
        let mut arena = Arena::default();
        let mut root = None;
        for i in 0..100u32 {
            let node = arena.add(format!("file{i:03}").into_bytes(), false, 0, 0);
            let (top, result) = arena.insert(root, node);
            assert_ne!(result, Insert::Duplicate);
            root = Some(top);
        }
        fn height(arena: &Arena, node: Option<usize>) -> usize {
            node.map_or(0, |n| 1 + height(arena, arena.nodes[n].left).max(height(arena, arena.nodes[n].right)))
        }
        assert!(height(&arena, root) <= 8);
        assert_eq!(arena.prefix(root).len(), 100);
        let node = arena.add(b"FILE050".to_vec(), false, 0, 0);
        assert_eq!(arena.insert(root, node).1, Insert::Duplicate);
    }
}
