//! The geometry of spatial navigation: which sibling lies in a direction and which of them is nearest.
//!
//! A line-by-line port of the static helpers of `SpatialNavigationService` (core 4.2.0): `getCutoffCoordinate`,
//! `getRefCorners`, `isAdjacentSlice`, `getPrimaryAxisDistance`, `getSecondaryAxisDistance`,
//! `sortSiblingsByPriority`, the sibling filter of `smartNavigate` and `getChildClosestToOrigin`. Pure functions
//! over [`FocusableComponentLayout`]: no DOM, no engine state.

use std::cmp::Ordering;
use std::rc::Rc;

use super::types::{Direction, FocusableComponentLayout};

/// A sibling whose overlap with the current element on the secondary axis is at least this share of the current
/// element's size is "adjacent" (straight ahead); the others are "diagonal".
pub const ADJACENT_SLICE_THRESHOLD: f64 = 0.2;
/// Adjacent slice is 5 times more important than diagonal.
pub const ADJACENT_SLICE_WEIGHT: f64 = 5.0;
pub const DIAGONAL_SLICE_WEIGHT: f64 = 1.0;
/// Main coordinate distance is 5 times more important.
pub const MAIN_COORDINATE_WEIGHT: f64 = 5.0;

/// `WritingDirection`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum WritingDirection {
    #[default]
    Ltr,
    Rtl,
}

/// `'corners' | 'center' | 'edges'`: how the distance on the secondary axis is measured.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum DistanceCalculationMethod {
    /// The smallest distance between any corner of one and any corner of the other (the default).
    #[default]
    Corners,
    /// The distance between the two centres.
    Center,
    /// The smaller of the distances between the two near edges and between the two far edges.
    Edges,
}

impl DistanceCalculationMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            DistanceCalculationMethod::Corners => "corners",
            DistanceCalculationMethod::Center => "center",
            DistanceCalculationMethod::Edges => "edges",
        }
    }
}

/// `CornerCoordinates`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CornerCoordinates {
    pub x: f64,
    pub y: f64,
}

/// Two corners of an element: `a` is always the leftmost / topmost one, `b` the rightmost / bottommost one.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Corners {
    pub a: CornerCoordinates,
    pub b: CornerCoordinates,
}

/// `customDistanceCalculationFunction(refCorners, siblingCorners, isVerticalDirection, distanceCalculationMethod)`.
pub type DistanceCalculationFunction = Rc<dyn Fn(Corners, Corners, bool, DistanceCalculationMethod) -> f64>;

/// Down is always incremental; right is in a left-to-right layout, left in a right-to-left one.
pub fn is_incremental_direction(direction: Direction, writing_direction: WritingDirection) -> bool {
    direction == Direction::Down
        || match writing_direction {
            WritingDirection::Ltr => direction == Direction::Right,
            WritingDirection::Rtl => direction == Direction::Left,
        }
}

/// Used to determine the coordinate that will be used to filter items that are over the "edge".
pub fn get_cutoff_coordinate(
    is_vertical: bool,
    is_incremental: bool,
    is_sibling: bool,
    layout: &FocusableComponentLayout,
    writing_direction: WritingDirection,
) -> f64 {
    let ltr = writing_direction == WritingDirection::Ltr;
    let item_start = if is_vertical {
        layout.top
    } else if ltr {
        layout.left
    } else {
        layout.right()
    };
    let item_end = if is_vertical {
        layout.bottom()
    } else if ltr {
        layout.right()
    } else {
        layout.left
    };
    if is_incremental {
        if is_sibling {
            item_start
        } else {
            item_end
        }
    } else if is_sibling {
        item_end
    } else {
        item_start
    }
}

/// Returns two corners (a and b) coordinates that are used as a reference points, where "a" is always leftmost and
/// topmost corner, and "b" is rightmost bottommost corner: for the current element the edge that faces the
/// direction, for a sibling (`is_sibling`) the edge that faces the current element.
pub fn get_ref_corners(direction: Direction, is_sibling: bool, layout: &FocusableComponentLayout) -> Corners {
    match direction {
        Direction::Up => {
            let y = if is_sibling { layout.bottom() } else { layout.top };
            Corners {
                a: CornerCoordinates { x: layout.left, y },
                b: CornerCoordinates { x: layout.right(), y },
            }
        }
        Direction::Down => {
            let y = if is_sibling { layout.top } else { layout.bottom() };
            Corners {
                a: CornerCoordinates { x: layout.left, y },
                b: CornerCoordinates { x: layout.right(), y },
            }
        }
        Direction::Left => {
            let x = if is_sibling { layout.right() } else { layout.left };
            Corners {
                a: CornerCoordinates { x, y: layout.top },
                b: CornerCoordinates { x, y: layout.bottom() },
            }
        }
        Direction::Right => {
            let x = if is_sibling { layout.left } else { layout.right() };
            Corners {
                a: CornerCoordinates { x, y: layout.top },
                b: CornerCoordinates { x, y: layout.bottom() },
            }
        }
    }
}

fn coordinate(corner: CornerCoordinates, use_x: bool) -> f64 {
    if use_x {
        corner.x
    } else {
        corner.y
    }
}

/// Calculates if the sibling node is intersecting enough with the ref node by the secondary coordinate.
pub fn is_adjacent_slice(ref_corners: Corners, sibling_corners: Corners, is_vertical_direction: bool) -> bool {
    let ref_coordinate_a = coordinate(ref_corners.a, is_vertical_direction);
    let ref_coordinate_b = coordinate(ref_corners.b, is_vertical_direction);
    let sibling_coordinate_a = coordinate(sibling_corners.a, is_vertical_direction);
    let sibling_coordinate_b = coordinate(sibling_corners.b, is_vertical_direction);

    let threshold_distance = (ref_coordinate_b - ref_coordinate_a) * ADJACENT_SLICE_THRESHOLD;
    let intersection_length = js_max(
        0.0,
        js_min(ref_coordinate_b, sibling_coordinate_b) - js_max(ref_coordinate_a, sibling_coordinate_a),
    );
    intersection_length >= threshold_distance
}

/// The distance along the direction of travel, between the facing edges.
pub fn get_primary_axis_distance(
    ref_corners: Corners,
    sibling_corners: Corners,
    is_vertical_direction: bool,
) -> f64 {
    let use_x = !is_vertical_direction;
    (coordinate(sibling_corners.a, use_x) - coordinate(ref_corners.a, use_x)).abs()
}

/// The distance across the direction of travel, measured with `distance_calculation_method` (or entirely by
/// `custom_distance_calculation_function` when there is one).
pub fn get_secondary_axis_distance(
    ref_corners: Corners,
    sibling_corners: Corners,
    is_vertical_direction: bool,
    distance_calculation_method: DistanceCalculationMethod,
    custom_distance_calculation_function: Option<&DistanceCalculationFunction>,
) -> f64 {
    if let Some(custom) = custom_distance_calculation_function {
        return custom(
            ref_corners,
            sibling_corners,
            is_vertical_direction,
            distance_calculation_method,
        );
    }

    let ref_coordinate_a = coordinate(ref_corners.a, is_vertical_direction);
    let ref_coordinate_b = coordinate(ref_corners.b, is_vertical_direction);
    let sibling_coordinate_a = coordinate(sibling_corners.a, is_vertical_direction);
    let sibling_coordinate_b = coordinate(sibling_corners.b, is_vertical_direction);

    match distance_calculation_method {
        DistanceCalculationMethod::Center => {
            let ref_coordinate_center = (ref_coordinate_a + ref_coordinate_b) / 2.0;
            let sibling_coordinate_center = (sibling_coordinate_a + sibling_coordinate_b) / 2.0;
            (ref_coordinate_center - sibling_coordinate_center).abs()
        }
        DistanceCalculationMethod::Edges => {
            // 1. Find the minimum and maximum coordinates for both ref and sibling
            let ref_coordinate_edge_min = js_min(ref_coordinate_a, ref_coordinate_b);
            let sibling_coordinate_edge_min = js_min(sibling_coordinate_a, sibling_coordinate_b);
            let ref_coordinate_edge_max = js_max(ref_coordinate_a, ref_coordinate_b);
            let sibling_coordinate_edge_max = js_max(sibling_coordinate_a, sibling_coordinate_b);
            // 2. Calculate the distances between the closest edges
            let min_edge_distance = (ref_coordinate_edge_min - sibling_coordinate_edge_min).abs();
            let max_edge_distance = (ref_coordinate_edge_max - sibling_coordinate_edge_max).abs();
            // 3. Return the smallest distance between the edges
            js_min(min_edge_distance, max_edge_distance)
        }
        // Default to corners
        DistanceCalculationMethod::Corners => [
            (sibling_coordinate_a - ref_coordinate_a).abs(),
            (sibling_coordinate_a - ref_coordinate_b).abs(),
            (sibling_coordinate_b - ref_coordinate_a).abs(),
            (sibling_coordinate_b - ref_coordinate_b).abs(),
        ]
        .into_iter()
        .fold(f64::INFINITY, js_min),
    }
}

/// How a sibling scored against the current element (the numbers Norigin logs in debug mode).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SiblingPriority {
    pub is_adjacent_slice: bool,
    pub primary_axis_distance: f64,
    pub secondary_axis_distance: f64,
    /// `primary * MAIN_COORDINATE_WEIGHT + secondary`.
    pub total_distance_points: f64,
    /// The sort key: the higher this value is, the less prioritised the candidate is.
    pub priority: f64,
}

/// The iteratee of `sortSiblingsByPriority`: the priority of one sibling seen from `ref_corners` (the current
/// element's [`get_ref_corners`] with `is_sibling = false`).
pub fn sibling_priority(
    ref_corners: Corners,
    sibling_layout: &FocusableComponentLayout,
    direction: Direction,
    distance_calculation_method: DistanceCalculationMethod,
    custom_distance_calculation_function: Option<&DistanceCalculationFunction>,
) -> SiblingPriority {
    let is_vertical_direction = direction.is_vertical();
    let sibling_corners = get_ref_corners(direction, true, sibling_layout);
    let is_adjacent_slice = is_adjacent_slice(ref_corners, sibling_corners, is_vertical_direction);

    let along = get_primary_axis_distance(ref_corners, sibling_corners, is_vertical_direction);
    let across = get_secondary_axis_distance(
        ref_corners,
        sibling_corners,
        is_vertical_direction,
        distance_calculation_method,
        custom_distance_calculation_function,
    );
    // For a diagonal candidate the two swap roles: what counts five times is how far it is off to the side.
    let (primary_axis_distance, secondary_axis_distance) = if is_adjacent_slice {
        (along, across)
    } else {
        (across, along)
    };

    let total_distance_points = primary_axis_distance * MAIN_COORDINATE_WEIGHT + secondary_axis_distance;
    // + 1 here is in case of distance is zero, but we still want to apply Adjacent priority weight
    let priority = (total_distance_points + 1.0)
        / if is_adjacent_slice {
            ADJACENT_SLICE_WEIGHT
        } else {
            DIAGONAL_SLICE_WEIGHT
        };

    SiblingPriority {
        is_adjacent_slice,
        primary_axis_distance,
        secondary_axis_distance,
        total_distance_points,
        priority,
    }
}

/// Inspired by: <https://developer.mozilla.org/en-US/docs/Mozilla/Firefox_OS_for_TV/TV_remote_control_navigation#Algorithm_design>.
/// Ref Corners are the 2 corners of the current component in the direction of navigation; they are used as a base
/// to measure adjacent slices. Returns `siblings` sorted from the best candidate to the worst (a stable sort, as
/// lodash's `sortBy`: equal candidates keep their order).
pub fn sort_siblings_by_priority<T>(
    siblings: Vec<T>,
    layout_of: impl Fn(&T) -> &FocusableComponentLayout,
    current_layout: &FocusableComponentLayout,
    direction: Direction,
    distance_calculation_method: DistanceCalculationMethod,
    custom_distance_calculation_function: Option<&DistanceCalculationFunction>,
) -> Vec<T> {
    let ref_corners = get_ref_corners(direction, false, current_layout);
    sort_by(siblings, |sibling| {
        sibling_priority(
            ref_corners,
            layout_of(sibling),
            direction,
            distance_calculation_method,
            custom_distance_calculation_function,
        )
        .priority
    })
}

/// The sibling filter of `smartNavigate`: whether a sibling with `sibling_layout` lies in `direction` from an
/// element whose cutoff coordinate (its far edge in that direction) is `current_cutoff_coordinate`.
pub fn is_sibling_in_direction(
    direction: Direction,
    writing_direction: WritingDirection,
    current_cutoff_coordinate: f64,
    sibling_layout: &FocusableComponentLayout,
) -> bool {
    let is_vertical_direction = direction.is_vertical();
    let is_incremental_direction = is_incremental_direction(direction, writing_direction);
    let sibling_cutoff_coordinate = get_cutoff_coordinate(
        is_vertical_direction,
        is_incremental_direction,
        true,
        sibling_layout,
        writing_direction,
    );
    if is_vertical_direction {
        if is_incremental_direction {
            sibling_cutoff_coordinate >= current_cutoff_coordinate // vertical next
        } else {
            sibling_cutoff_coordinate <= current_cutoff_coordinate // vertical previous
        }
    } else if writing_direction == WritingDirection::Ltr {
        if is_incremental_direction {
            sibling_cutoff_coordinate >= current_cutoff_coordinate // horizontal LTR next
        } else {
            sibling_cutoff_coordinate <= current_cutoff_coordinate // horizontal LTR previous
        }
    } else if is_incremental_direction {
        sibling_cutoff_coordinate <= current_cutoff_coordinate // horizontal RTL next
    } else {
        sibling_cutoff_coordinate >= current_cutoff_coordinate // horizontal RTL previous
    }
}

/// The whole choice `smartNavigate` makes among siblings: those that lie in `direction` from `current_layout`,
/// best first. `siblings` are the focusable siblings without the current element, in registration order.
pub fn siblings_in_direction<T>(
    siblings: Vec<T>,
    layout_of: impl Fn(&T) -> &FocusableComponentLayout,
    current_layout: &FocusableComponentLayout,
    direction: Direction,
    writing_direction: WritingDirection,
    distance_calculation_method: DistanceCalculationMethod,
    custom_distance_calculation_function: Option<&DistanceCalculationFunction>,
) -> Vec<T> {
    let current_cutoff_coordinate = get_cutoff_coordinate(
        direction.is_vertical(),
        is_incremental_direction(direction, writing_direction),
        false,
        current_layout,
        writing_direction,
    );
    let candidates: Vec<T> = siblings
        .into_iter()
        .filter(|sibling| {
            is_sibling_in_direction(
                direction,
                writing_direction,
                current_cutoff_coordinate,
                layout_of(sibling),
            )
        })
        .collect();
    sort_siblings_by_priority(
        candidates,
        layout_of,
        current_layout,
        direction,
        distance_calculation_method,
        custom_distance_calculation_function,
    )
}

/// The comparator of `getChildClosestToOrigin`: the distance of a layout from the corner reading starts at (top
/// left; top right of a `window_inner_width` wide window in a right-to-left layout).
pub fn distance_to_origin(
    layout: &FocusableComponentLayout,
    writing_direction: WritingDirection,
    window_inner_width: f64,
) -> f64 {
    match writing_direction {
        WritingDirection::Ltr => layout.left.abs() + layout.top.abs(),
        WritingDirection::Rtl => (window_inner_width - layout.right()).abs() + layout.top.abs(),
    }
}

/// `getChildClosestToOrigin`: the child nearest the origin; the first of them when several are equally near.
pub fn get_child_closest_to_origin<T>(
    children: Vec<T>,
    layout_of: impl Fn(&T) -> &FocusableComponentLayout,
    writing_direction: WritingDirection,
    window_inner_width: f64,
) -> Option<T> {
    sort_by(children, |child| {
        distance_to_origin(layout_of(child), writing_direction, window_inner_width)
    })
    .into_iter()
    .next()
}

/// lodash's `sortBy(collection, iteratee)` for a numeric iteratee: a stable ascending sort, the iteratee called
/// once per element, NaN last.
pub fn sort_by<T>(items: Vec<T>, iteratee: impl Fn(&T) -> f64) -> Vec<T> {
    let mut keyed: Vec<(f64, T)> = items.into_iter().map(|item| (iteratee(&item), item)).collect();
    keyed.sort_by(|(a, _), (b, _)| compare_ascending(*a, *b));
    keyed.into_iter().map(|(_, item)| item).collect()
}

/// lodash's `compareAscending` for numbers. PORT-NOTE: lodash answers "greater" for NaN against NaN in both
/// orders, which is not an order a Rust sort may be given; two NaN compare equal here (they stay in their order,
/// after every number, which is where lodash's sort left them too).
fn compare_ascending(value: f64, other: f64) -> Ordering {
    match (value.is_nan(), other.is_nan()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        (false, false) => value.partial_cmp(&other).unwrap_or(Ordering::Equal),
    }
}

/// `Math.max(a, b)`: NaN when either is NaN (`f64::max` would ignore it).
fn js_max(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else {
        a.max(b)
    }
}

/// `Math.min(a, b)`: NaN when either is NaN.
fn js_min(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else {
        a.min(b)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: f64, top: f64, width: f64, height: f64) -> FocusableComponentLayout {
        FocusableComponentLayout::from_rect(left, top, width, height)
    }

    /// Named layouts, so a test reads as the picture it describes.
    fn pick(
        current: &FocusableComponentLayout,
        siblings: &[(&'static str, FocusableComponentLayout)],
        direction: Direction,
    ) -> Vec<&'static str> {
        pick_with(
            current,
            siblings,
            direction,
            WritingDirection::Ltr,
            DistanceCalculationMethod::Corners,
        )
    }

    fn pick_with(
        current: &FocusableComponentLayout,
        siblings: &[(&'static str, FocusableComponentLayout)],
        direction: Direction,
        writing_direction: WritingDirection,
        method: DistanceCalculationMethod,
    ) -> Vec<&'static str> {
        siblings_in_direction(
            siblings.to_vec(),
            |(_, layout)| layout,
            current,
            direction,
            writing_direction,
            method,
            None,
        )
        .into_iter()
        .map(|(name, _)| name)
        .collect()
    }

    #[test]
    fn right_and_bottom_are_derived_from_the_rectangle() {
        let layout = rect(10.0, 20.0, 30.0, 40.0);
        assert_eq!(layout.right(), 40.0);
        assert_eq!(layout.bottom(), 60.0);
    }

    #[test]
    fn the_cutoff_is_the_far_edge_of_the_current_element_and_the_near_edge_of_a_sibling() {
        let layout = rect(100.0, 200.0, 50.0, 20.0);
        let ltr = WritingDirection::Ltr;
        // vertical: down (incremental), up
        assert_eq!(get_cutoff_coordinate(true, true, false, &layout, ltr), 220.0);
        assert_eq!(get_cutoff_coordinate(true, true, true, &layout, ltr), 200.0);
        assert_eq!(get_cutoff_coordinate(true, false, false, &layout, ltr), 200.0);
        assert_eq!(get_cutoff_coordinate(true, false, true, &layout, ltr), 220.0);
        // horizontal, left to right: right (incremental), left
        assert_eq!(get_cutoff_coordinate(false, true, false, &layout, ltr), 150.0);
        assert_eq!(get_cutoff_coordinate(false, true, true, &layout, ltr), 100.0);
        assert_eq!(get_cutoff_coordinate(false, false, false, &layout, ltr), 100.0);
        assert_eq!(get_cutoff_coordinate(false, false, true, &layout, ltr), 150.0);
        // horizontal, right to left: start and end swap
        let rtl = WritingDirection::Rtl;
        assert_eq!(get_cutoff_coordinate(false, true, false, &layout, rtl), 100.0);
        assert_eq!(get_cutoff_coordinate(false, true, true, &layout, rtl), 150.0);
        assert_eq!(get_cutoff_coordinate(false, false, false, &layout, rtl), 150.0);
        assert_eq!(get_cutoff_coordinate(false, false, true, &layout, rtl), 100.0);
    }

    #[test]
    fn incremental_directions_follow_the_writing_direction() {
        assert!(is_incremental_direction(Direction::Down, WritingDirection::Ltr));
        assert!(is_incremental_direction(Direction::Down, WritingDirection::Rtl));
        assert!(!is_incremental_direction(Direction::Up, WritingDirection::Ltr));
        assert!(is_incremental_direction(Direction::Right, WritingDirection::Ltr));
        assert!(!is_incremental_direction(Direction::Left, WritingDirection::Ltr));
        assert!(is_incremental_direction(Direction::Left, WritingDirection::Rtl));
        assert!(!is_incremental_direction(Direction::Right, WritingDirection::Rtl));
    }

    #[test]
    fn ref_corners_are_the_facing_edges() {
        let layout = rect(10.0, 20.0, 30.0, 40.0); // right 40, bottom 60
        let corner = |x, y| CornerCoordinates { x, y };
        // The current element: the edge it leaves through.
        assert_eq!(
            get_ref_corners(Direction::Up, false, &layout),
            Corners {
                a: corner(10.0, 20.0),
                b: corner(40.0, 20.0)
            }
        );
        assert_eq!(
            get_ref_corners(Direction::Down, false, &layout),
            Corners {
                a: corner(10.0, 60.0),
                b: corner(40.0, 60.0)
            }
        );
        assert_eq!(
            get_ref_corners(Direction::Left, false, &layout),
            Corners {
                a: corner(10.0, 20.0),
                b: corner(10.0, 60.0)
            }
        );
        assert_eq!(
            get_ref_corners(Direction::Right, false, &layout),
            Corners {
                a: corner(40.0, 20.0),
                b: corner(40.0, 60.0)
            }
        );
        // A sibling: the edge it is entered through.
        assert_eq!(
            get_ref_corners(Direction::Up, true, &layout),
            Corners {
                a: corner(10.0, 60.0),
                b: corner(40.0, 60.0)
            }
        );
        assert_eq!(
            get_ref_corners(Direction::Down, true, &layout),
            Corners {
                a: corner(10.0, 20.0),
                b: corner(40.0, 20.0)
            }
        );
        assert_eq!(
            get_ref_corners(Direction::Left, true, &layout),
            Corners {
                a: corner(40.0, 20.0),
                b: corner(40.0, 60.0)
            }
        );
        assert_eq!(
            get_ref_corners(Direction::Right, true, &layout),
            Corners {
                a: corner(10.0, 20.0),
                b: corner(10.0, 60.0)
            }
        );
    }

    #[test]
    fn a_slice_is_adjacent_from_a_fifth_of_overlap() {
        let current = get_ref_corners(Direction::Down, false, &rect(0.0, 0.0, 100.0, 50.0));
        let below = |left: f64| get_ref_corners(Direction::Down, true, &rect(left, 60.0, 100.0, 50.0));
        assert!(is_adjacent_slice(current, below(0.0), true)); // full overlap
        assert!(is_adjacent_slice(current, below(80.0), true)); // exactly 20 of 100
        assert!(!is_adjacent_slice(current, below(81.0), true)); // 19 of 100
        assert!(!is_adjacent_slice(current, below(150.0), true)); // none
        assert!(is_adjacent_slice(current, below(-80.0), true));
        assert!(!is_adjacent_slice(current, below(-81.0), true));
        // A zero-size current element is adjacent to everything (threshold 0).
        let point = get_ref_corners(Direction::Down, false, &rect(0.0, 0.0, 0.0, 0.0));
        assert!(is_adjacent_slice(point, below(500.0), true));
    }

    #[test]
    fn the_primary_distance_is_between_the_facing_edges() {
        let current = get_ref_corners(Direction::Right, false, &rect(0.0, 0.0, 100.0, 50.0));
        let sibling = get_ref_corners(Direction::Right, true, &rect(130.0, 10.0, 100.0, 50.0));
        assert_eq!(get_primary_axis_distance(current, sibling, false), 30.0);
        let current = get_ref_corners(Direction::Up, false, &rect(0.0, 200.0, 100.0, 50.0));
        let sibling = get_ref_corners(Direction::Up, true, &rect(0.0, 100.0, 100.0, 50.0));
        assert_eq!(get_primary_axis_distance(current, sibling, true), 50.0);
    }

    #[test]
    fn the_secondary_distance_depends_on_the_method() {
        // Going down from x 0..100 to a sibling at x 30..80.
        let current = get_ref_corners(Direction::Down, false, &rect(0.0, 0.0, 100.0, 50.0));
        let sibling = get_ref_corners(Direction::Down, true, &rect(30.0, 60.0, 50.0, 50.0));
        let distance = |method| get_secondary_axis_distance(current, sibling, true, method, None);
        // corners: min(|30-0|, |30-100|, |80-0|, |80-100|)
        assert_eq!(distance(DistanceCalculationMethod::Corners), 20.0);
        // center: |50 - 55|
        assert_eq!(distance(DistanceCalculationMethod::Center), 5.0);
        // edges: min(|0-30|, |100-80|)
        assert_eq!(distance(DistanceCalculationMethod::Edges), 20.0);

        let sibling = get_ref_corners(Direction::Down, true, &rect(10.0, 60.0, 50.0, 50.0));
        let distance = |method| get_secondary_axis_distance(current, sibling, true, method, None);
        assert_eq!(distance(DistanceCalculationMethod::Corners), 10.0);
        assert_eq!(distance(DistanceCalculationMethod::Center), 15.0);
        assert_eq!(distance(DistanceCalculationMethod::Edges), 10.0);
    }

    #[test]
    fn a_custom_distance_function_replaces_the_method() {
        let custom: DistanceCalculationFunction = Rc::new(|reference, sibling, vertical, method| {
            assert!(vertical);
            assert_eq!(method, DistanceCalculationMethod::Edges);
            (reference.a.x - sibling.a.x).abs() + 1000.0
        });
        let current = get_ref_corners(Direction::Down, false, &rect(0.0, 0.0, 100.0, 50.0));
        let sibling = get_ref_corners(Direction::Down, true, &rect(30.0, 60.0, 50.0, 50.0));
        assert_eq!(
            get_secondary_axis_distance(current, sibling, true, DistanceCalculationMethod::Edges, Some(&custom)),
            1030.0
        );
    }

    #[test]
    fn priority_weighs_the_main_axis_five_times_and_adjacent_five_times() {
        let current = rect(0.0, 0.0, 100.0, 50.0);
        let ref_corners = get_ref_corners(Direction::Down, false, &current);

        // Straight below, 10 away, same x: primary 10, secondary 0 -> (10 * 5 + 0 + 1) / 5.
        let adjacent = sibling_priority(
            ref_corners,
            &rect(0.0, 60.0, 100.0, 50.0),
            Direction::Down,
            DistanceCalculationMethod::Corners,
            None,
        );
        assert!(adjacent.is_adjacent_slice);
        assert_eq!(adjacent.primary_axis_distance, 10.0);
        assert_eq!(adjacent.secondary_axis_distance, 0.0);
        assert_eq!(adjacent.total_distance_points, 50.0);
        assert_eq!(adjacent.priority, 51.0 / 5.0);

        // Below and off to the right (x 150..250), 10 away: diagonal, so the sideways distance (corners:
        // |150 - 100| = 50) is the primary one and the 10 below is secondary -> (50 * 5 + 10 + 1) / 1.
        let diagonal = sibling_priority(
            ref_corners,
            &rect(150.0, 60.0, 100.0, 50.0),
            Direction::Down,
            DistanceCalculationMethod::Corners,
            None,
        );
        assert!(!diagonal.is_adjacent_slice);
        assert_eq!(diagonal.primary_axis_distance, 50.0);
        assert_eq!(diagonal.secondary_axis_distance, 10.0);
        assert_eq!(diagonal.total_distance_points, 260.0);
        assert_eq!(diagonal.priority, 261.0);

        // Touching and aligned: the "+ 1" keeps the adjacent weight meaningful at distance zero.
        let touching = sibling_priority(
            ref_corners,
            &rect(0.0, 50.0, 100.0, 50.0),
            Direction::Down,
            DistanceCalculationMethod::Corners,
            None,
        );
        assert_eq!(touching.priority, 1.0 / 5.0);
    }

    #[test]
    fn only_siblings_past_the_far_edge_are_candidates() {
        let current = rect(100.0, 100.0, 100.0, 100.0); // right 200, bottom 200
        let siblings = [
            ("left", rect(0.0, 100.0, 90.0, 100.0)),
            ("right", rect(210.0, 100.0, 90.0, 100.0)),
            ("above", rect(100.0, 0.0, 100.0, 90.0)),
            ("below", rect(100.0, 210.0, 100.0, 90.0)),
            // Overlaps the current element: starts before its right / bottom edge, so it is in no direction.
            ("overlapping", rect(150.0, 150.0, 100.0, 100.0)),
        ];
        assert_eq!(pick(&current, &siblings, Direction::Right), vec!["right"]);
        assert_eq!(pick(&current, &siblings, Direction::Left), vec!["left"]);
        assert_eq!(pick(&current, &siblings, Direction::Up), vec!["above"]);
        assert_eq!(pick(&current, &siblings, Direction::Down), vec!["below"]);
    }

    #[test]
    fn a_sibling_that_touches_the_edge_is_a_candidate() {
        let current = rect(0.0, 0.0, 100.0, 100.0);
        let siblings = [("touching", rect(100.0, 0.0, 100.0, 100.0))];
        assert_eq!(pick(&current, &siblings, Direction::Right), vec!["touching"]);
        assert!(pick(&current, &siblings, Direction::Left).is_empty());
    }

    #[test]
    fn in_a_grid_the_neighbour_straight_ahead_wins() {
        // 3 x 3 cards of 100 x 100 with a 20 gap.
        let card = |column: f64, row: f64| rect(column * 120.0, row * 120.0, 100.0, 100.0);
        let names = ["a1", "b1", "c1", "a2", "b2", "c2", "a3", "b3", "c3"];
        let mut siblings = Vec::new();
        for (index, name) in names.into_iter().enumerate() {
            if name != "b2" {
                siblings.push((name, card((index % 3) as f64, (index / 3) as f64)));
            }
        }
        let current = card(1.0, 1.0); // b2
        assert_eq!(pick(&current, &siblings, Direction::Right).first(), Some(&"c2"));
        assert_eq!(pick(&current, &siblings, Direction::Left).first(), Some(&"a2"));
        assert_eq!(pick(&current, &siblings, Direction::Up).first(), Some(&"b1"));
        assert_eq!(pick(&current, &siblings, Direction::Down).first(), Some(&"b3"));
        // Everything in the column to the right is a candidate, the aligned one first, then the diagonals.
        assert_eq!(pick(&current, &siblings, Direction::Right), vec!["c2", "c1", "c3"]);
    }

    #[test]
    fn an_adjacent_candidate_further_away_beats_a_nearer_diagonal_one() {
        let current = rect(0.0, 0.0, 100.0, 50.0);
        let siblings = [
            // 10 below, but completely off to the right: (|120 - 100| * 5 + 10 + 1) / 1 = 111
            ("near-diagonal", rect(120.0, 60.0, 100.0, 50.0)),
            // 300 below, aligned: (300 * 5 + 0 + 1) / 5 = 300.2
            ("far-adjacent", rect(0.0, 350.0, 100.0, 50.0)),
            // 80 below, aligned: (80 * 5 + 0 + 1) / 5 = 80.2
            ("adjacent", rect(0.0, 130.0, 100.0, 50.0)),
        ];
        assert_eq!(
            pick(&current, &siblings, Direction::Down),
            vec!["adjacent", "near-diagonal", "far-adjacent"]
        );
    }

    #[test]
    fn equal_candidates_keep_their_registration_order() {
        // Two cards below, mirrored around the current one: same priority, the first registered wins.
        let current = rect(100.0, 0.0, 100.0, 50.0);
        let left = ("left", rect(0.0, 60.0, 140.0, 50.0));
        let right = ("right", rect(160.0, 60.0, 140.0, 50.0));
        assert_eq!(
            pick(&current, &[left.clone(), right.clone()], Direction::Down),
            vec!["left", "right"]
        );
        assert_eq!(pick(&current, &[right, left], Direction::Down), vec!["right", "left"]);
    }

    #[test]
    fn the_distance_method_changes_the_winner() {
        // Going down from a wide element: one candidate shares its left edge, the other sits under its centre.
        let current = rect(0.0, 0.0, 300.0, 50.0);
        let siblings = [
            ("edge-aligned", rect(0.0, 60.0, 100.0, 50.0)),
            ("centred", rect(110.0, 60.0, 80.0, 50.0)),
        ];
        let first = |method| {
            pick_with(&current, &siblings, Direction::Down, WritingDirection::Ltr, method)
                .first()
                .copied()
        };
        assert_eq!(first(DistanceCalculationMethod::Corners), Some("edge-aligned"));
        assert_eq!(first(DistanceCalculationMethod::Edges), Some("edge-aligned"));
        assert_eq!(first(DistanceCalculationMethod::Center), Some("centred"));
    }

    #[test]
    fn right_to_left_mirrors_the_horizontal_filter() {
        let current = rect(100.0, 0.0, 100.0, 100.0);
        let siblings = [
            ("on-the-left", rect(0.0, 0.0, 90.0, 100.0)),
            ("on-the-right", rect(210.0, 0.0, 90.0, 100.0)),
        ];
        let rtl = |direction| {
            pick_with(
                &current,
                &siblings,
                direction,
                WritingDirection::Rtl,
                DistanceCalculationMethod::Corners,
            )
        };
        assert_eq!(rtl(Direction::Left), vec!["on-the-left"]);
        assert_eq!(rtl(Direction::Right), vec!["on-the-right"]);
    }

    #[test]
    fn the_child_closest_to_the_origin_is_chosen_and_ties_keep_their_order() {
        let children = vec![
            ("far", rect(300.0, 10.0, 10.0, 10.0)),
            ("near", rect(20.0, 30.0, 10.0, 10.0)),
            ("same-as-near", rect(30.0, 20.0, 10.0, 10.0)),
        ];
        let closest = get_child_closest_to_origin(children.clone(), |(_, l)| l, WritingDirection::Ltr, 0.0);
        assert_eq!(closest.map(|(name, _)| name), Some("near"));
        // Right to left: measured from the top right corner of the window.
        let closest = get_child_closest_to_origin(children, |(_, l)| l, WritingDirection::Rtl, 320.0);
        assert_eq!(closest.map(|(name, _)| name), Some("far"));
        let none: Vec<(&str, FocusableComponentLayout)> = Vec::new();
        assert!(get_child_closest_to_origin(none, |(_, l)| l, WritingDirection::Ltr, 0.0).is_none());
    }

    #[test]
    fn unmeasured_layouts_are_all_candidates_in_registration_order() {
        // What a page without layout (and jsdom, in the original's tests) gives: everything at 0,0 with no size.
        let zero = rect(0.0, 0.0, 0.0, 0.0);
        let siblings = [("first", zero.clone()), ("second", zero.clone())];
        for direction in Direction::ALL {
            assert_eq!(pick(&zero, &siblings, direction), vec!["first", "second"]);
        }
    }

    #[test]
    fn sort_by_is_stable_and_puts_nan_last() {
        let sorted = sort_by(
            vec![
                ("a", 2.0),
                ("b", f64::NAN),
                ("c", 1.0),
                ("d", 2.0),
                ("e", -0.0),
                ("f", 0.0),
            ],
            |item| item.1,
        );
        let names: Vec<&str> = sorted.into_iter().map(|item| item.0).collect();
        assert_eq!(names, vec!["e", "f", "c", "a", "d", "b"]);
    }

    #[test]
    fn a_nan_layout_is_never_in_a_direction() {
        let current = rect(0.0, 0.0, 100.0, 100.0);
        let siblings = [("broken", rect(f64::NAN, f64::NAN, f64::NAN, f64::NAN))];
        for direction in Direction::ALL {
            assert!(pick(&current, &siblings, direction).is_empty());
        }
    }
}
