//! Connector routes that go around other elements.
//!
//! Orthogonal routes are found on a grid made from the edges of the
//! obstacles near the connector (each grown by a clearance margin): a
//! shortest path with a penalty per bend, leaving and entering the attached
//! shapes perpendicular to their sides, as the editor's elbow arrows do.
//! When no such path exists the editor's own elbow layout is used.

use std::cmp::Ordering;
use std::collections::BinaryHeap;

/// Space kept between a route and the boxes it passes.
const CLEARANCE: f64 = 16.0;
/// The straight run out of (and into) an attached side before any turn.
const STUB: f64 = 28.0;
/// Cost of a bend, in world units of length.
const BEND: f64 = 40.0;
/// How far around the two ends the router looks for a detour.
const SEARCH_MARGIN: f64 = 320.0;
/// Coordinates closer than this count as one grid line.
const EPS: f64 = 0.5;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Rect {
    pub(super) fn right(&self) -> f64 {
        self.x + self.width
    }
    pub(super) fn bottom(&self) -> f64 {
        self.y + self.height
    }
    pub(super) fn center(&self) -> (f64, f64) {
        (self.x + self.width / 2.0, self.y + self.height / 2.0)
    }
    fn grown(&self, by: f64) -> Rect {
        Rect {
            x: self.x - by,
            y: self.y - by,
            width: self.width + by * 2.0,
            height: self.height + by * 2.0,
        }
    }
    /// Strictly inside: points on the edge are outside.
    fn contains(&self, (x, y): (f64, f64)) -> bool {
        x > self.x + EPS && x < self.right() - EPS && y > self.y + EPS && y < self.bottom() - EPS
    }
    fn intersects(&self, other: &Rect) -> bool {
        self.x < other.right()
            && other.x < self.right()
            && self.y < other.bottom()
            && other.y < self.bottom()
    }
    /// Whether the segment a-b passes through the inside of the box.
    pub(super) fn crossed_by(&self, a: (f64, f64), b: (f64, f64)) -> bool {
        // Liang-Barsky clipping against the box shrunk by EPS.
        let (x0, y0, x1, y1) = (
            self.x + EPS,
            self.y + EPS,
            self.right() - EPS,
            self.bottom() - EPS,
        );
        if x0 >= x1 || y0 >= y1 {
            return false;
        }
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        let mut t0: f64 = 0.0;
        let mut t1: f64 = 1.0;
        for (p, q) in [
            (-dx, a.0 - x0),
            (dx, x1 - a.0),
            (-dy, a.1 - y0),
            (dy, y1 - a.1),
        ] {
            if p == 0.0 {
                if q < 0.0 {
                    return false;
                }
                continue;
            }
            let r = q / p;
            if p < 0.0 {
                t0 = t0.max(r);
            } else {
                t1 = t1.min(r);
            }
            if t0 > t1 {
                return false;
            }
        }
        t1 - t0 > 1e-9
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Side {
    North,
    East,
    South,
    West,
}

impl Side {
    pub(super) fn parse(binding: &str) -> Option<Side> {
        match binding {
            "n" | "top" => Some(Side::North),
            "e" | "right" => Some(Side::East),
            "s" | "bottom" => Some(Side::South),
            "w" | "left" => Some(Side::West),
            _ => None,
        }
    }
    /// The editor's binding spelling.
    pub(super) fn binding(self) -> &'static str {
        match self {
            Side::North => "n",
            Side::East => "e",
            Side::South => "s",
            Side::West => "w",
        }
    }
    fn vector(self) -> (f64, f64) {
        match self {
            Side::North => (0.0, -1.0),
            Side::East => (1.0, 0.0),
            Side::South => (0.0, 1.0),
            Side::West => (-1.0, 0.0),
        }
    }
    fn index(self) -> usize {
        self as usize
    }
    fn horizontal(self) -> bool {
        matches!(self, Side::East | Side::West)
    }
    const ALL: [Side; 4] = [Side::North, Side::East, Side::South, Side::West];

    /// The side of `rect` that faces `toward`, as the editor's `attachPoint`.
    pub(super) fn facing(rect: &Rect, toward: (f64, f64)) -> Side {
        let (cx, cy) = rect.center();
        let (dx, dy) = (toward.0 - cx, toward.1 - cy);
        if dx.abs() * rect.height >= dy.abs() * rect.width {
            if dx >= 0.0 {
                Side::East
            } else {
                Side::West
            }
        } else if dy >= 0.0 {
            Side::South
        } else {
            Side::North
        }
    }
}

/// The middle of a side.
pub(super) fn attach_point(rect: &Rect, side: Side) -> (f64, f64) {
    let (cx, cy) = rect.center();
    match side {
        Side::North => (cx, rect.y),
        Side::East => (rect.right(), cy),
        Side::South => (cx, rect.bottom()),
        Side::West => (rect.x, cy),
    }
}

/// One end of a connector: a point, or a side of an attached box.
#[derive(Debug, Clone, Copy)]
pub(super) enum End {
    Free((f64, f64)),
    /// An attached box with a fixed side, or `None` to pick the best side.
    Attached(Rect, Option<Side>),
}

impl End {
    fn anchor(&self) -> (f64, f64) {
        match self {
            End::Free(point) => *point,
            End::Attached(rect, _) => rect.center(),
        }
    }
}

/// A computed route and the sides it attaches to.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Route {
    pub points: Vec<(f64, f64)>,
    pub start_side: Option<Side>,
    pub end_side: Option<Side>,
}

/// A straight connector between the facing sides (or points).
pub(super) fn straight(start: End, end: End) -> Route {
    let (start_point, start_side) = end_point(start, end.anchor());
    let (end_point_, end_side) = end_point(end, start.anchor());
    Route {
        points: vec![start_point, end_point_],
        start_side,
        end_side,
    }
}

fn end_point(end: End, toward: (f64, f64)) -> ((f64, f64), Option<Side>) {
    match end {
        End::Free(point) => (point, None),
        End::Attached(rect, side) => {
            let side = side.unwrap_or_else(|| Side::facing(&rect, toward));
            (attach_point(&rect, side), Some(side))
        }
    }
}

/// An orthogonal route around `obstacles`. Attached ends with no fixed side
/// try the side facing the other end and the two beside it, preferring the
/// facing one.
pub(super) fn orthogonal(start: End, end: End, obstacles: &[Rect]) -> Route {
    let candidates = |this: End, other: End| -> Vec<(Option<Side>, f64)> {
        match this {
            End::Free(_) => vec![(None, 0.0)],
            End::Attached(_, Some(side)) => vec![(Some(side), 0.0)],
            End::Attached(rect, None) => {
                let facing = Side::facing(&rect, other.anchor());
                Side::ALL
                    .into_iter()
                    .filter(|side| side.index() != (facing.index() + 2) % 4)
                    .map(|side| (Some(side), if side == facing { 0.0 } else { BEND * 1.5 }))
                    .collect()
            }
        }
    };
    let mut best: Option<(f64, Route)> = None;
    for (start_side, start_penalty) in candidates(start, end) {
        for (end_side, end_penalty) in candidates(end, start) {
            let fixed_start = fix(start, start_side, end.anchor());
            let fixed_end = fix(end, end_side, start.anchor());
            let Some((cost, points)) = search(fixed_start, fixed_end, obstacles) else {
                continue;
            };
            let cost = cost + start_penalty + end_penalty;
            if best
                .as_ref()
                .is_none_or(|(best_cost, _)| cost < *best_cost - 1e-6)
            {
                best = Some((
                    cost,
                    Route {
                        points,
                        start_side: fixed_start.side,
                        end_side: fixed_end.side,
                    },
                ));
            }
        }
    }
    if let Some((_, route)) = best {
        return route;
    }
    // Boxed in: fall back to the editor's elbow layout between facing sides.
    let s = fix(start, None, end.anchor());
    let e = fix(end, None, start.anchor());
    Route {
        points: elbow_points(s.point, e.point, s.side, e.side),
        start_side: s.side,
        end_side: e.side,
    }
}

#[derive(Debug, Clone, Copy)]
struct Fixed {
    point: (f64, f64),
    side: Option<Side>,
    /// The attached box, which the route may not cross after its stub.
    rect: Option<Rect>,
}

fn fix(end: End, side: Option<Side>, toward: (f64, f64)) -> Fixed {
    match end {
        End::Free(point) => Fixed {
            point,
            side: None,
            rect: None,
        },
        End::Attached(rect, fixed) => {
            let side = fixed
                .or(side)
                .unwrap_or_else(|| Side::facing(&rect, toward));
            Fixed {
                point: attach_point(&rect, side),
                side: Some(side),
                rect: Some(rect),
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
struct State {
    cost: f64,
    node: usize,
    dir: usize,
}

impl Eq for State {}
impl Ord for State {
    fn cmp(&self, other: &Self) -> Ordering {
        other.cost.total_cmp(&self.cost)
    }
}
impl PartialOrd for State {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn dedup_sorted(mut values: Vec<f64>) -> Vec<f64> {
    values.sort_by(f64::total_cmp);
    values.dedup_by(|a, b| (*a - *b).abs() < EPS);
    values
}

/// Grid lines through every obstacle edge and the stubs, plus the middle of
/// each gap so routes can run down the centre of a channel.
fn grid_lines(mut values: Vec<f64>) -> Vec<f64> {
    values = dedup_sorted(values);
    let mids: Vec<f64> = values.windows(2).map(|w| (w[0] + w[1]) / 2.0).collect();
    values.extend(mids);
    dedup_sorted(values)
}

/// Shortest bend-penalised path between two fixed ends.
fn search(start: Fixed, end: Fixed, obstacles: &[Rect]) -> Option<(f64, Vec<(f64, f64)>)> {
    let out_of = |fixed: &Fixed| match fixed.side {
        Some(side) => {
            let (vx, vy) = side.vector();
            (fixed.point.0 + vx * STUB, fixed.point.1 + vy * STUB)
        }
        None => fixed.point,
    };
    let (s1, e1) = (out_of(&start), out_of(&end));
    let area = Rect {
        x: s1.0.min(e1.0),
        y: s1.1.min(e1.1),
        width: (s1.0 - e1.0).abs(),
        height: (s1.1 - e1.1).abs(),
    }
    .grown(SEARCH_MARGIN);

    // Obstacles near the route, plus the attached boxes themselves so the
    // route never doubles back through them.
    let mut blocks: Vec<Rect> = obstacles
        .iter()
        .map(|o| o.grown(CLEARANCE))
        .filter(|o| o.intersects(&area))
        .collect();
    for fixed in [&start, &end] {
        if let Some(rect) = fixed.rect {
            blocks.push(rect.grown(CLEARANCE.min(STUB - 4.0)));
        }
    }
    // The stub points must stay usable even inside a neighbour's margin.
    let blocked = |p: (f64, f64)| blocks.iter().any(|b| b.contains(p));

    let mut xs = vec![s1.0, e1.0, area.x, area.right()];
    let mut ys = vec![s1.1, e1.1, area.y, area.bottom()];
    for b in &blocks {
        xs.extend([b.x, b.right()]);
        ys.extend([b.y, b.bottom()]);
    }
    let xs = grid_lines(
        xs.into_iter()
            .filter(|x| *x >= area.x - EPS && *x <= area.right() + EPS)
            .collect(),
    );
    let ys = grid_lines(
        ys.into_iter()
            .filter(|y| *y >= area.y - EPS && *y <= area.bottom() + EPS)
            .collect(),
    );
    let (nx, ny) = (xs.len(), ys.len());
    let at = |i: usize, j: usize| (xs[i], ys[j]);
    let find = |values: &[f64], v: f64| values.iter().position(|x| (x - v).abs() < EPS);
    let start_node = (find(&xs, s1.0)?, find(&ys, s1.1)?);
    let end_node = (find(&xs, e1.0)?, find(&ys, e1.1)?);
    let id = |i: usize, j: usize| j * nx + i;
    let open: Vec<bool> = (0..nx * ny)
        .map(|n| {
            let (i, j) = (n % nx, n / nx);
            (i, j) == start_node || (i, j) == end_node || !blocked(at(i, j))
        })
        .collect();

    // Directions follow `Side::index`: 0 north, 1 east, 2 south, 3 west.
    let step = |i: usize, j: usize, dir: usize| -> Option<(usize, usize)> {
        match dir {
            0 if j > 0 => Some((i, j - 1)),
            1 if i + 1 < nx => Some((i + 1, j)),
            2 if j + 1 < ny => Some((i, j + 1)),
            3 if i > 0 => Some((i - 1, j)),
            _ => None,
        }
    };
    let start_dir = start.side.map(Side::index);
    // Arriving at the end stub, the route must head into the end's side.
    let end_dir = end.side.map(|side| (side.index() + 2) % 4);

    let states = nx * ny * 4;
    let mut cost = vec![f64::INFINITY; states];
    let mut prev = vec![usize::MAX; states];
    let mut heap = BinaryHeap::new();
    for dir in 0..4 {
        let initial = match start_dir {
            Some(d) if d != dir => BEND,
            _ => 0.0,
        };
        let state = id(start_node.0, start_node.1) * 4 + dir;
        cost[state] = initial;
        heap.push(State {
            cost: initial,
            node: id(start_node.0, start_node.1),
            dir,
        });
    }
    let goal = id(end_node.0, end_node.1);
    let mut found = None;
    while let Some(State { cost: c, node, dir }) = heap.pop() {
        if c > cost[node * 4 + dir] {
            continue;
        }
        if node == goal {
            let arrive = match end_dir {
                Some(d) if d != dir => BEND,
                _ => 0.0,
            };
            found = Some((c + arrive, node * 4 + dir));
            break;
        }
        let (i, j) = (node % nx, node / nx);
        for next_dir in 0..4 {
            // Never reverse along the same line.
            if next_dir == (dir + 2) % 4 {
                continue;
            }
            let Some((ni, nj)) = step(i, j, next_dir) else {
                continue;
            };
            let next = id(ni, nj);
            if !open[next] {
                continue;
            }
            let (a, b) = (at(i, j), at(ni, nj));
            let mid = ((a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0);
            if blocked(mid) {
                continue;
            }
            let length = (b.0 - a.0).abs() + (b.1 - a.1).abs();
            let turn = if next_dir == dir { 0.0 } else { BEND };
            let next_cost = c + length + turn;
            let state = next * 4 + next_dir;
            if next_cost < cost[state] {
                cost[state] = next_cost;
                prev[state] = node * 4 + dir;
                heap.push(State {
                    cost: next_cost,
                    node: next,
                    dir: next_dir,
                });
            }
        }
    }
    let (total, mut state) = found?;
    let mut path = Vec::new();
    loop {
        let node = state / 4;
        path.push(at(node % nx, node / nx));
        let back = prev[state];
        if back == usize::MAX {
            break;
        }
        state = back;
    }
    path.reverse();
    let mut points = vec![start.point];
    points.extend(path);
    points.push(end.point);
    Some((total, collapse(points)))
}

/// Drops repeated points and the middle of straight runs.
fn collapse(points: Vec<(f64, f64)>) -> Vec<(f64, f64)> {
    let mut out: Vec<(f64, f64)> = Vec::with_capacity(points.len());
    for p in points {
        if out
            .last()
            .is_some_and(|q| (q.0 - p.0).abs() < 0.01 && (q.1 - p.1).abs() < 0.01)
        {
            continue;
        }
        out.push(p);
        while out.len() >= 3 {
            let n = out.len();
            let (a, b, c) = (out[n - 3], out[n - 2], out[n - 1]);
            let straight = ((a.0 - b.0).abs() < 2.0 && (b.0 - c.0).abs() < 2.0)
                || ((a.1 - b.1).abs() < 2.0 && (b.1 - c.1).abs() < 2.0);
            if !straight {
                break;
            }
            out.remove(n - 2);
        }
    }
    out
}

/// The editor's `elbowPoints` (`geometry/elbow.ts`), used when the router
/// cannot find a way through.
pub(super) fn elbow_points(
    from: (f64, f64),
    to: (f64, f64),
    start: Option<Side>,
    end: Option<Side>,
) -> Vec<(f64, f64)> {
    const ALIGN: f64 = 2.0;
    const ELBOW_STUB: f64 = 36.0;
    let (dx, dy) = (to.0 - from.0, to.1 - from.1);
    if dx.abs() < ALIGN || dy.abs() < ALIGN {
        return vec![from, to];
    }
    let infer = |a: (f64, f64), b: (f64, f64)| {
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        if dx.abs() >= dy.abs() {
            if dx >= 0.0 {
                Side::East
            } else {
                Side::West
            }
        } else if dy >= 0.0 {
            Side::South
        } else {
            Side::North
        }
    };
    let sh = start.unwrap_or_else(|| infer(from, to));
    let eh = end.unwrap_or_else(|| infer(to, from));
    let available = if sh.horizontal() && eh.horizontal() {
        dx.abs()
    } else if !sh.horizontal() && !eh.horizontal() {
        dy.abs()
    } else {
        dx.abs().min(dy.abs())
    };
    let stub = if available >= ELBOW_STUB * 2.0 + 20.0 {
        ELBOW_STUB
    } else {
        (available / 3.0).round().max(8.0)
    };
    let (sv, ev) = (sh.vector(), eh.vector());
    let a = (from.0 + sv.0 * stub, from.1 + sv.1 * stub);
    let b = (to.0 + ev.0 * stub, to.1 + ev.1 * stub);
    let mid: Vec<(f64, f64)> = match (sh.horizontal(), eh.horizontal()) {
        (true, true) if sh == eh => {
            let x = if sh == Side::East {
                a.0.max(b.0)
            } else {
                a.0.min(b.0)
            };
            vec![(x, a.1), (x, b.1)]
        }
        (true, true) => {
            let can_drop = if sh == Side::East {
                a.0 <= b.0 + ALIGN
            } else {
                a.0 >= b.0 - ALIGN
            };
            let spine = if can_drop { a.0 } else { (a.0 + b.0) / 2.0 };
            vec![(spine, b.1)]
        }
        (false, false) if sh == eh => {
            let y = if sh == Side::South {
                a.1.max(b.1)
            } else {
                a.1.min(b.1)
            };
            vec![(a.0, y), (b.0, y)]
        }
        (false, false) => {
            let can_cross = if sh == Side::South {
                a.1 <= b.1 + ALIGN
            } else {
                a.1 >= b.1 - ALIGN
            };
            let spine = if can_cross { a.1 } else { (a.1 + b.1) / 2.0 };
            vec![(b.0, spine)]
        }
        (true, false) => {
            let ahead = if sh == Side::East {
                b.0 >= a.0 - ALIGN
            } else {
                b.0 <= a.0 + ALIGN
            };
            let into = if eh == Side::South {
                a.1 >= b.1 - ALIGN
            } else {
                a.1 <= b.1 + ALIGN
            };
            if ahead && into {
                vec![(b.0, a.1)]
            } else {
                vec![(a.0, b.1)]
            }
        }
        (false, true) => {
            let ahead = if sh == Side::South {
                b.1 >= a.1 - ALIGN
            } else {
                b.1 <= a.1 + ALIGN
            };
            let into = if eh == Side::East {
                a.0 >= b.0 - ALIGN
            } else {
                a.0 <= b.0 + ALIGN
            };
            if ahead && into {
                vec![(a.0, b.1)]
            } else {
                vec![(b.0, a.1)]
            }
        }
    };
    let mut points = vec![from, a];
    points.extend(mid);
    points.extend([b, to]);
    collapse(points)
}

/// The point `fraction` of the way along a polyline, by length.
pub(super) fn point_along(points: &[(f64, f64)], fraction: f64) -> (f64, f64) {
    let total: f64 = points
        .windows(2)
        .map(|w| (w[1].0 - w[0].0).hypot(w[1].1 - w[0].1))
        .sum();
    let mut left = total * fraction.clamp(0.0, 1.0);
    for w in points.windows(2) {
        let length = (w[1].0 - w[0].0).hypot(w[1].1 - w[0].1);
        if left <= length && length > 0.0 {
            let t = left / length;
            return (
                w[0].0 + (w[1].0 - w[0].0) * t,
                w[0].1 + (w[1].1 - w[0].1) * t,
            );
        }
        left -= length;
    }
    points.last().copied().unwrap_or_default()
}

/// The editor's `arrowLabelAnchor`: the middle vertex, or the middle of the
/// central segment. Labels sit here after any move in the editor.
pub(super) fn label_anchor(points: &[(f64, f64)]) -> (f64, f64) {
    match points.len() {
        0 => (0.0, 0.0),
        1 => points[0],
        n if n % 2 == 1 => points[n / 2],
        n => {
            let (a, b) = (points[n / 2 - 1], points[n / 2]);
            ((a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0)
        }
    }
}

/// Whether any segment of the route passes through one of the boxes.
pub(super) fn crosses(points: &[(f64, f64)], rect: &Rect) -> bool {
    points.windows(2).any(|w| rect.crossed_by(w[0], w[1]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: f64, y: f64, w: f64, h: f64) -> Rect {
        Rect {
            x,
            y,
            width: w,
            height: h,
        }
    }

    fn orthogonal_only(points: &[(f64, f64)]) -> bool {
        points
            .windows(2)
            .all(|w| (w[0].0 - w[1].0).abs() < 0.01 || (w[0].1 - w[1].1).abs() < 0.01)
    }

    #[test]
    fn an_open_line_is_straight_between_facing_sides() {
        let a = rect(0.0, 0.0, 100.0, 60.0);
        let b = rect(300.0, 0.0, 100.0, 60.0);
        let route = orthogonal(End::Attached(a, None), End::Attached(b, None), &[]);
        assert_eq!(route.points, vec![(100.0, 30.0), (300.0, 30.0)]);
        assert_eq!(
            (route.start_side, route.end_side),
            (Some(Side::East), Some(Side::West))
        );
    }

    #[test]
    fn routes_go_around_a_box_in_the_way() {
        let a = rect(0.0, 0.0, 100.0, 60.0);
        let b = rect(500.0, 0.0, 100.0, 60.0);
        let wall = rect(220.0, -40.0, 120.0, 140.0);
        let route = orthogonal(End::Attached(a, None), End::Attached(b, None), &[wall]);
        assert!(orthogonal_only(&route.points), "{:?}", route.points);
        assert!(!crosses(&route.points, &wall), "{:?}", route.points);
        assert!(!crosses(&route.points, &a) && !crosses(&route.points, &b));
        assert_eq!(route.points.first(), Some(&(100.0, 30.0)));
        assert_eq!(route.points.last(), Some(&(500.0, 30.0)));
        // Around, not through: the detour clears the wall by the margin.
        let lowest = route
            .points
            .iter()
            .map(|p| p.1)
            .fold(f64::INFINITY, f64::min);
        let highest = route
            .points
            .iter()
            .map(|p| p.1)
            .fold(f64::NEG_INFINITY, f64::max);
        assert!(lowest <= -40.0 - CLEARANCE + 0.01 || highest >= 100.0 + CLEARANCE - 0.01);
    }

    #[test]
    fn fixed_sides_are_kept() {
        let a = rect(0.0, 0.0, 100.0, 60.0);
        let b = rect(300.0, 200.0, 100.0, 60.0);
        let route = orthogonal(
            End::Attached(a, Some(Side::South)),
            End::Attached(b, Some(Side::North)),
            &[],
        );
        assert_eq!(route.points.first(), Some(&(50.0, 60.0)));
        assert_eq!(route.points.last(), Some(&(350.0, 200.0)));
        assert!(orthogonal_only(&route.points));
        assert!(
            route.points[1].1 > 60.0,
            "leaves downward: {:?}",
            route.points
        );
    }

    #[test]
    fn a_boxed_in_end_falls_back_to_the_editor_elbow() {
        let a = rect(0.0, 0.0, 100.0, 60.0);
        let b = rect(400.0, 300.0, 100.0, 60.0);
        // A cage around b with no gap wider than the clearance.
        let cage = [
            rect(330.0, 230.0, 240.0, 20.0),
            rect(330.0, 410.0, 240.0, 20.0),
            rect(330.0, 230.0, 20.0, 200.0),
            rect(550.0, 230.0, 20.0, 200.0),
        ];
        let route = orthogonal(End::Attached(a, None), End::Attached(b, None), &cage);
        // b lies more below than beside a, so the facing sides are south and north.
        assert_eq!(route.points.first(), Some(&(50.0, 60.0)));
        assert_eq!(route.points.last(), Some(&(450.0, 300.0)));
        assert_eq!(
            route.points,
            elbow_points(
                (50.0, 60.0),
                (450.0, 300.0),
                Some(Side::South),
                Some(Side::North)
            )
        );
        assert!(orthogonal_only(&route.points));
    }

    #[test]
    fn labels_sit_at_the_editors_anchor_or_a_fraction_along() {
        let points = [(0.0, 0.0), (100.0, 0.0), (100.0, 100.0)];
        assert_eq!(label_anchor(&points), (100.0, 0.0));
        assert_eq!(label_anchor(&points[..2]), (50.0, 0.0));
        assert_eq!(point_along(&points, 0.25), (50.0, 0.0));
        assert_eq!(point_along(&points, 0.75), (100.0, 50.0));
    }

    #[test]
    fn segments_crossing_boxes_are_detected() {
        let r = rect(0.0, 0.0, 10.0, 10.0);
        assert!(r.crossed_by((-5.0, 5.0), (15.0, 5.0)));
        assert!(!r.crossed_by((-5.0, 0.0), (15.0, 0.0)), "along an edge");
        assert!(!r.crossed_by((-5.0, 20.0), (15.0, 20.0)));
    }
}
