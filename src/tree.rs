//! Split-tree model and layout math for tabs/panes. No Wayland, no App state.

use crate::render::Rect;
use std::collections::HashMap;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Axis {
    LeftRight,
    TopBottom,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DropZone {
    Swap,
    Left,
    Right,
    Top,
    Bottom,
}

#[derive(Clone)]
pub enum Node {
    Leaf(u64),
    Split { axis: Axis, ratio: f32, a: Box<Node>, b: Box<Node> },
}

pub fn node_contains(node: &Node, id: u64) -> bool {
    match node {
        Node::Leaf(x) => *x == id,
        Node::Split { a, b, .. } => node_contains(a, id) || node_contains(b, id),
    }
}

pub fn leaves_of(node: &Node, out: &mut Vec<u64>) {
    match node {
        Node::Leaf(x) => out.push(*x),
        Node::Split { a, b, .. } => {
            leaves_of(a, out);
            leaves_of(b, out);
        }
    }
}

fn leaf_count(node: &Node) -> usize {
    match node {
        Node::Leaf(_) => 1,
        Node::Split { a, b, .. } => leaf_count(a) + leaf_count(b),
    }
}

/// Balance every split proportionally to its leaf counts.
pub fn equalize_node(node: &mut Node) {
    if let Node::Split { ratio, a, b, .. } = node {
        equalize_node(a);
        equalize_node(b);
        let la = leaf_count(a);
        let lb = leaf_count(b);
        if la + lb > 0 {
            *ratio = (la as f32 / (la + lb) as f32).clamp(0.1, 0.9);
        }
    }
}

pub fn remove_leaf(node: Node, id: u64) -> Option<Node> {
    match node {
        Node::Leaf(x) => {
            if x == id { None } else { Some(Node::Leaf(x)) }
        }
        Node::Split { axis, ratio, a, b } => {
            if node_contains(&a, id) {
                match remove_leaf(*a, id) {
                    Some(na) => Some(Node::Split { axis, ratio, a: Box::new(na), b }),
                    None => Some(*b),
                }
            } else if node_contains(&b, id) {
                match remove_leaf(*b, id) {
                    Some(nb) => Some(Node::Split { axis, ratio, a, b: Box::new(nb) }),
                    None => Some(*a),
                }
            } else {
                Some(Node::Split { axis, ratio, a, b })
            }
        }
    }
}

pub fn layout_node(node: &Node, rect: Rect, out: &mut HashMap<u64, Rect>, pane_gap: i32) {
    match node {
        Node::Leaf(id) => {
            out.insert(*id, rect);
        }
        Node::Split { axis, ratio, a, b } => {
            match axis {
                Axis::LeftRight => {
                    let gap = pane_gap.clamp(0, rect.w.saturating_sub(2));
                    let usable = (rect.w - gap).max(2);
                    let wa = ((usable as f32 * ratio).round() as i32).clamp(1, usable - 1);
                    layout_node(a, Rect::new(rect.x, rect.y, wa, rect.h), out, pane_gap);
                    layout_node(b, Rect::new(rect.x + wa + gap, rect.y, usable - wa, rect.h), out, pane_gap);
                }
                Axis::TopBottom => {
                    let gap = pane_gap.clamp(0, rect.h.saturating_sub(2));
                    let usable = (rect.h - gap).max(2);
                    let ha = ((usable as f32 * ratio).round() as i32).clamp(1, usable - 1);
                    layout_node(a, Rect::new(rect.x, rect.y, rect.w, ha), out, pane_gap);
                    layout_node(b, Rect::new(rect.x, rect.y + ha + gap, rect.w, usable - ha), out, pane_gap);
                }
            }
        }
    }
}

pub fn split_hit(node: &Node, rect: Rect, px: f64, py: f64, tol: f64, path: &mut Vec<bool>, pane_gap: i32) -> Option<(Vec<bool>, Axis)> {
    let Node::Split { axis, ratio, a, b } = node else { return None };
    let (wa, ha, gap) = match axis {
        Axis::LeftRight => {
            let gap = pane_gap.clamp(0, rect.w.saturating_sub(2));
            let usable = (rect.w - gap).max(2);
            let wa = ((usable as f32 * ratio).round() as i32).clamp(1, usable - 1);
            (wa, usable - wa, gap)
        }
        Axis::TopBottom => {
            let gap = pane_gap.clamp(0, rect.h.saturating_sub(2));
            let usable = (rect.h - gap).max(2);
            let ha = ((usable as f32 * ratio).round() as i32).clamp(1, usable - 1);
            (usable - ha, ha, gap)
        }
    };
    match axis {
        Axis::LeftRight => {
            let div = rect.x as f64 + wa as f64 + gap as f64 / 2.0;
            if (px - div).abs() <= tol && py >= rect.y as f64 && py < (rect.y + rect.h) as f64 {
                return Some((path.clone(), Axis::LeftRight));
            }
            path.push(false);
            if let Some(h) = split_hit(a, Rect::new(rect.x, rect.y, wa, rect.h), px, py, tol, path, pane_gap) {
                return Some(h);
            }
            path.pop();
            path.push(true);
            if let Some(h) = split_hit(b, Rect::new(rect.x + wa + gap, rect.y, ha, rect.h), px, py, tol, path, pane_gap) {
                return Some(h);
            }
            path.pop();
        }
        Axis::TopBottom => {
            let div = rect.y as f64 + ha as f64 + gap as f64 / 2.0;
            if (py - div).abs() <= tol && px >= rect.x as f64 && px < (rect.x + rect.w) as f64 {
                return Some((path.clone(), Axis::TopBottom));
            }
            path.push(false);
            if let Some(h) = split_hit(a, Rect::new(rect.x, rect.y, rect.w, ha), px, py, tol, path, pane_gap) {
                return Some(h);
            }
            path.pop();
            path.push(true);
            if let Some(h) = split_hit(b, Rect::new(rect.x, rect.y + ha + gap, rect.w, wa), px, py, tol, path, pane_gap) {
                return Some(h);
            }
            path.pop();
        }
    }
    None
}

pub fn apply_split_drag(node: &mut Node, rect: Rect, path: &[bool], px: f64, py: f64, pane_gap: i32) -> bool {
    let Node::Split { axis, ratio, a, b } = node else { return false };
    if path.is_empty() {
        let usable = match axis {
            Axis::LeftRight => {
                let gap = pane_gap.clamp(0, rect.w.saturating_sub(2));
                (rect.w - gap).max(2) as f32
            }
            Axis::TopBottom => {
                let gap = pane_gap.clamp(0, rect.h.saturating_sub(2));
                (rect.h - gap).max(2) as f32
            }
        };
        match axis {
            Axis::LeftRight => {
                *ratio = ((px - rect.x as f64) as f32 / usable).clamp(0.1, 0.9);
            }
            Axis::TopBottom => {
                *ratio = ((py - rect.y as f64) as f32 / usable).clamp(0.1, 0.9);
            }
        }
        return true;
    }
    let (wa, ha, gap) = match axis {
        Axis::LeftRight => {
            let gap = pane_gap.clamp(0, rect.w.saturating_sub(2));
            let usable = (rect.w - gap).max(2);
            let wa = ((usable as f32 * *ratio).round() as i32).clamp(1, usable - 1);
            (wa, usable - wa, gap)
        }
        Axis::TopBottom => {
            let gap = pane_gap.clamp(0, rect.h.saturating_sub(2));
            let usable = (rect.h - gap).max(2);
            let ha = ((usable as f32 * *ratio).round() as i32).clamp(1, usable - 1);
            (usable - ha, ha, gap)
        }
    };
    let go_b = path[0];
    let rest = &path[1..];
    match axis {
        Axis::LeftRight => {
            if go_b {
                apply_split_drag(b, Rect::new(rect.x + wa + gap, rect.y, ha, rect.h), rest, px, py, pane_gap)
            } else {
                apply_split_drag(a, Rect::new(rect.x, rect.y, wa, rect.h), rest, px, py, pane_gap)
            }
        }
        Axis::TopBottom => {
            if go_b {
                apply_split_drag(b, Rect::new(rect.x, rect.y + ha + gap, rect.w, wa), rest, px, py, pane_gap)
            } else {
                apply_split_drag(a, Rect::new(rect.x, rect.y, rect.w, ha), rest, px, py, pane_gap)
            }
        }
    }
}

pub fn drop_zone(rect: Rect, px: f64, py: f64) -> DropZone {
    let w = rect.w.max(1) as f64;
    let h = rect.h.max(1) as f64;
    let rx = ((px - rect.x as f64) / w).clamp(0.0, 1.0);
    let ry = ((py - rect.y as f64) / h).clamp(0.0, 1.0);
    let dl = rx;
    let dr = 1.0 - rx;
    let dt = ry;
    let db = 1.0 - ry;
    let min = dl.min(dr).min(dt).min(db);
    if min >= 0.28 {
        DropZone::Swap
    } else if min == dl {
        DropZone::Left
    } else if min == dr {
        DropZone::Right
    } else if min == dt {
        DropZone::Top
    } else {
        DropZone::Bottom
    }
}

pub fn dock_leaf(node: &mut Node, target: u64, src: u64, zone: DropZone) -> bool {
    match node {
        Node::Leaf(id) if *id == target => {
            let (axis, a, b) = match zone {
                DropZone::Left => (Axis::LeftRight, src, target),
                DropZone::Right => (Axis::LeftRight, target, src),
                DropZone::Top => (Axis::TopBottom, src, target),
                DropZone::Bottom => (Axis::TopBottom, target, src),
                DropZone::Swap => return false,
            };
            *node = Node::Split {
                axis,
                ratio: 0.5,
                a: Box::new(Node::Leaf(a)),
                b: Box::new(Node::Leaf(b)),
            };
            true
        }
        Node::Leaf(_) => false,
        Node::Split { a, b, .. } => dock_leaf(a, target, src, zone) || dock_leaf(b, target, src, zone),
    }
}

pub fn swap_leaves(node: &mut Node, a: u64, b: u64) {
    match node {
        Node::Leaf(id) => {
            if *id == a {
                *id = b;
            } else if *id == b {
                *id = a;
            }
        }
        Node::Split { a: na, b: nb, .. } => {
            swap_leaves(na, a, b);
            swap_leaves(nb, a, b);
        }
    }
}

pub fn swap_adjacent_leaves(node: &mut Node, id: u64, delta: i32) -> bool {
    let mut leaves = Vec::new();
    leaves_of(node, &mut leaves);
    if leaves.len() < 2 {
        return false;
    }
    let Some(idx) = leaves.iter().position(|x| *x == id) else {
        return false;
    };
    let n = leaves.len() as i32;
    let target = (idx as i32 + delta).rem_euclid(n) as usize;
    if target == idx {
        return false;
    }
    let other = leaves[target];
    swap_leaves(node, id, other);
    true
}

pub fn split_leaf(node: &mut Node, id: u64, axis: Axis, new_id: u64) -> bool {
    match node {
        Node::Leaf(x) => {
            if *x == id {
                let old = *x;
                *node = Node::Split {
                    axis,
                    ratio: 0.5,
                    a: Box::new(Node::Leaf(old)),
                    b: Box::new(Node::Leaf(new_id)),
                };
                true
            } else {
                false
            }
        }
        Node::Split { a, b, .. } => split_leaf(a, id, axis, new_id) || split_leaf(b, id, axis, new_id),
    }
}

pub fn adjust_parent_split(node: &mut Node, id: u64, axis: Axis, delta: f32) -> bool {
    match node {
        Node::Leaf(_) => false,
        Node::Split { axis: sax, ratio, a, b } => {
            let a_direct = matches!(&**a, Node::Leaf(x) if *x == id);
            let b_direct = matches!(&**b, Node::Leaf(x) if *x == id);
            if a_direct || b_direct {
                if *sax == axis {
                    let sign = if a_direct { 1.0 } else { -1.0 };
                    *ratio = (*ratio + delta * sign).clamp(0.1, 0.9);
                    return true;
                }
                return false;
            }
            adjust_parent_split(a, id, axis, delta) || adjust_parent_split(b, id, axis, delta)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drop_zone_edges_and_center() {
        let r = Rect::new(0, 0, 100, 100);
        assert_eq!(drop_zone(r, 5.0, 50.0), DropZone::Left);
        assert_eq!(drop_zone(r, 95.0, 50.0), DropZone::Right);
        assert_eq!(drop_zone(r, 50.0, 5.0), DropZone::Top);
        assert_eq!(drop_zone(r, 50.0, 95.0), DropZone::Bottom);
        assert_eq!(drop_zone(r, 50.0, 50.0), DropZone::Swap);
    }

    #[test]
    fn dock_splits_target_into_two() {
        let root = Node::Split {
            axis: Axis::LeftRight,
            ratio: 0.5,
            a: Box::new(Node::Leaf(1)),
            b: Box::new(Node::Leaf(2)),
        };
        let mut rest = remove_leaf(root, 2).unwrap();
        assert!(dock_leaf(&mut rest, 1, 2, DropZone::Bottom));
        let mut rects = HashMap::new();
        layout_node(&rest, Rect::new(0, 0, 100, 100), &mut rects, 1);
        assert_eq!(rects.len(), 2);
        assert!(rects[&1].y < rects[&2].y);
    }

    #[test]
    fn swap_leaves_swaps_positions() {
        let mut root = Node::Split {
            axis: Axis::LeftRight,
            ratio: 0.5,
            a: Box::new(Node::Leaf(1)),
            b: Box::new(Node::Split {
                axis: Axis::TopBottom,
                ratio: 0.5,
                a: Box::new(Node::Leaf(2)),
                b: Box::new(Node::Leaf(3)),
            }),
        };
        swap_leaves(&mut root, 1, 3);
        let mut leaves = Vec::new();
        leaves_of(&root, &mut leaves);
        assert_eq!(leaves, vec![3, 2, 1]);
    }

    #[test]
    fn swap_adjacent_leaves_wraps_around() {
        let mut root = Node::Split {
            axis: Axis::LeftRight,
            ratio: 0.5,
            a: Box::new(Node::Leaf(1)),
            b: Box::new(Node::Split {
                axis: Axis::TopBottom,
                ratio: 0.5,
                a: Box::new(Node::Leaf(2)),
                b: Box::new(Node::Leaf(3)),
            }),
        };
        let order = |r: &Node| {
            let mut v = Vec::new();
            leaves_of(r, &mut v);
            v
        };
        assert!(swap_adjacent_leaves(&mut root, 1, 1));
        assert_eq!(order(&root), vec![2, 1, 3]);
        assert!(swap_adjacent_leaves(&mut root, 1, -1));
        assert_eq!(order(&root), vec![1, 2, 3]);
        assert!(swap_adjacent_leaves(&mut root, 1, -1));
        assert_eq!(order(&root), vec![3, 2, 1]);
        assert!(!swap_adjacent_leaves(&mut root, 99, 1));
    }

    #[test]
    fn divider_hit_and_drag_updates_ratio() {
        let area = Rect::new(0, 0, 201, 100);
        let mut root = Node::Split {
            axis: Axis::LeftRight,
            ratio: 0.5,
            a: Box::new(Node::Leaf(1)),
            b: Box::new(Node::Leaf(2)),
        };
        let mut path = Vec::new();
        let hit = split_hit(&root, area, 101.0, 50.0, 6.0, &mut path, 1).unwrap();
        assert!(hit.0.is_empty());
        assert_eq!(hit.1, Axis::LeftRight);
        assert!(split_hit(&root, area, 20.0, 50.0, 6.0, &mut path, 1).is_none());
        assert!(apply_split_drag(&mut root, area, &hit.0, 140.0, 50.0, 1));
        let ratio = match root {
            Node::Split { ratio, .. } => ratio,
            _ => 0.0,
        };
        assert!((ratio - 0.7).abs() < 0.02, "ratio={}", ratio);
    }
}
