//! Whether boxes fit inside a container, and where: the one place that talks
//! to the `binpack-3d` crate, so it can be swapped for another packer.
//!
//! `binpack-3d` packs one container at a time, greedily, in the order it's
//! given, turning items every way and stacking them only on something. Order
//! matters to a greedy packer, so a few orders are tried and the best kept.
//! Weight is checked by the caller, not here.

use binpack_3d::{
    algorithmen::Algorithmen3DBinPackaging, bin::Bin, items::Item, second_algorithmen::SecondAlgorithmen,
    vector::Vector3,
};

use crate::shipping::Size;

/// Where the items that fit went, and how much room they take up together.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fit {
    /// Indexes into the items given, in the order they were given.
    pub placed: Vec<usize>,
    /// The smallest box around everything placed, as the container's axes.
    pub extent: Size,
    /// Each placed item's corner and size as turned, with `placed`, for checking.
    pub positions: Vec<(Size, Size)>,
}

impl Fit {
    /// Whether all `count` items handed to the packer were placed.
    #[must_use]
    pub fn all_placed(&self, count: usize) -> bool {
        self.placed.len() == count
    }
}

fn dims(s: &Size) -> [u32; 3] {
    [s.length_mm, s.width_mm, s.height_mm].map(|d| u32::try_from(d.max(1)).unwrap_or(1))
}

/// What to put in first: bigger keys go first.
type Order = fn(&Size) -> (u64, u64);

fn sorted_desc(s: &Size) -> [u32; 3] {
    let mut d = dims(s);
    d.sort_unstable_by(|a, b| b.cmp(a));
    d
}

/// Packs as many `items` into `container` as it can.
///
/// Tries the items biggest first, longest first and widest first, and keeps
/// whichever places the most volume. Same input, same answer.
#[must_use]
pub fn pack(items: &[Size], container: &Size) -> Fit {
    pack_trying(items, container, 3)
}

/// [`pack`] trying biggest first only: about a third of the time when things
/// don't all fit, for baskets too big to try harder on.
#[must_use]
pub fn pack_quick(items: &[Size], container: &Size) -> Fit {
    pack_trying(items, container, 1)
}

fn pack_trying(items: &[Size], container: &Size, tries: usize) -> Fit {
    let orders: [Order; 3] = [
        |s| (s.volume_mm3().unsigned_abs(), u64::from(sorted_desc(s)[0])),
        |s| (u64::from(sorted_desc(s)[0]), s.volume_mm3().unsigned_abs()),
        |s| {
            let d = sorted_desc(s);
            (u64::from(d[0]) * u64::from(d[1]), s.volume_mm3().unsigned_abs())
        },
    ];
    let mut best: Option<(u64, Fit)> = None;
    for key in orders.into_iter().take(tries) {
        let mut order: Vec<usize> = (0..items.len()).collect();
        // Biggest first; ties keep the given order, so the answer is stable.
        order.sort_by(|&a, &b| key(&items[b]).cmp(&key(&items[a])).then(a.cmp(&b)));
        let fit = pack_in_order(items, &order, container);
        if fit.all_placed(items.len()) {
            return fit;
        }
        let volume: u64 = fit.placed.iter().map(|&i| items[i].volume_mm3().unsigned_abs()).sum();
        if best.as_ref().is_none_or(|(v, _)| volume > *v) {
            best = Some((volume, fit));
        }
    }
    best.map_or_else(
        || Fit {
            placed: Vec::new(),
            extent: Size::new(0, 0, 0),
            positions: Vec::new(),
        },
        |(_, fit)| fit,
    )
}

/// Whether every one of `items` fits in `container` together.
#[must_use]
pub fn fits(items: &[Size], container: &Size) -> bool {
    pack(items, container).all_placed(items.len())
}

fn pack_in_order(items: &[Size], order: &[usize], container: &Size) -> Fit {
    let bin_dims = dims(container);
    let [length, width, height] = bin_dims;
    let bin = Bin::new(0, Vector3::new(length, width, height), u32::MAX, 0);
    // The container's axes, longest first.
    let mut axes = [0, 1, 2];
    axes.sort_by_key(|&a| (std::cmp::Reverse(bin_dims[a]), a));
    let input: Vec<Item> = order
        .iter()
        .enumerate()
        .map(|(rank, &i)| {
            // The crate drops items that don't fit the way they're handed in,
            // before trying to turn them, so hand each one in turned to match
            // the container: longest side along its longest axis.
            let sorted = sorted_desc(&items[i]);
            let mut turned = [0; 3];
            for (k, &axis) in axes.iter().enumerate() {
                turned[axis] = sorted[k];
            }
            let [length, width, height] = turned;
            // The crate places items by `order`, then lightest first.
            Item::new(
                i32::try_from(i).unwrap_or(i32::MAX),
                Vector3::new(length, width, height),
                0,
                u32::try_from(rank).unwrap_or(u32::MAX),
            )
        })
        .collect();
    let sorted = SecondAlgorithmen::create_algorithmen(input, bin).and_then(SecondAlgorithmen::calculate);
    let Ok(sorted) = sorted else {
        return Fit {
            placed: Vec::new(),
            extent: Size::new(0, 0, 0),
            positions: Vec::new(),
        };
    };
    let mut placed: Vec<(usize, Size, Size)> = sorted
        .items
        .iter()
        .filter_map(|p| {
            let i = usize::try_from(p.item.id).ok()?;
            let mm = |v: u32| i32::try_from(v).unwrap_or(i32::MAX);
            Some((
                i,
                Size::new(mm(p.position.x), mm(p.position.y), mm(p.position.z)),
                Size::new(mm(p.item.size_cube.x), mm(p.item.size_cube.y), mm(p.item.size_cube.z)),
            ))
        })
        .collect();
    placed.sort_by_key(|(i, ..)| *i);
    let extent = placed.iter().fold(Size::new(0, 0, 0), |e, (_, at, size)| {
        Size::new(
            e.length_mm.max(at.length_mm + size.length_mm),
            e.width_mm.max(at.width_mm + size.width_mm),
            e.height_mm.max(at.height_mm + size.height_mm),
        )
    });
    Fit {
        placed: placed.iter().map(|(i, ..)| *i).collect(),
        extent,
        positions: placed.into_iter().map(|(_, at, size)| (at, size)).collect(),
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn overlaps(a: &(Size, Size), b: &(Size, Size)) -> bool {
        let span = |at: i32, len: i32, at2: i32, len2: i32| at < at2 + len2 && at2 < at + len;
        span(a.0.length_mm, a.1.length_mm, b.0.length_mm, b.1.length_mm)
            && span(a.0.width_mm, a.1.width_mm, b.0.width_mm, b.1.width_mm)
            && span(a.0.height_mm, a.1.height_mm, b.0.height_mm, b.1.height_mm)
    }

    #[test]
    fn turns_items_to_fit() {
        // A long knife box only fits a flyer lengthways.
        assert!(fits(&[Size::new(30, 100, 300)], &Size::new(365, 265, 30)));
        assert!(!fits(&[Size::new(30, 100, 400)], &Size::new(365, 265, 30)));
        // Two mugs side by side.
        assert!(fits(&[Size::new(110, 80, 80); 2], &Size::new(220, 80, 80)));
        assert!(!fits(&[Size::new(110, 80, 80); 3], &Size::new(220, 80, 80)));
    }

    #[test]
    fn reports_what_fits_and_how_much_room_it_takes() {
        let fit = pack(&[Size::new(110, 80, 80); 3], &Size::new(220, 80, 80));
        assert_eq!(fit.placed.len(), 2);
        let e = fit.extent;
        assert_eq!(e.volume_mm3(), 220 * 80 * 80);
    }

    fn size() -> impl Strategy<Value = Size> {
        (1..400i32, 1..400i32, 1..300i32).prop_map(|(l, w, h)| Size::new(l, w, h))
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        #[test]
        fn placements_stay_inside_and_never_overlap(items in prop::collection::vec(size(), 1..8), bin in size()) {
            let fit = pack(&items, &bin);
            prop_assert_eq!(fit.placed.len(), fit.positions.len());
            for (n, p) in fit.positions.iter().enumerate() {
                prop_assert!(p.0.length_mm + p.1.length_mm <= bin.length_mm);
                prop_assert!(p.0.width_mm + p.1.width_mm <= bin.width_mm);
                prop_assert!(p.0.height_mm + p.1.height_mm <= bin.height_mm);
                // Turned, but the same item.
                prop_assert_eq!(sorted_desc(&p.1), sorted_desc(&items[fit.placed[n]]));
                for q in &fit.positions[n + 1..] {
                    prop_assert!(!overlaps(p, q));
                }
            }
            prop_assert!(fit.extent.length_mm <= bin.length_mm && fit.extent.width_mm <= bin.width_mm && fit.extent.height_mm <= bin.height_mm);
        }

        #[test]
        fn same_input_same_answer(items in prop::collection::vec(size(), 1..8), bin in size()) {
            prop_assert_eq!(pack(&items, &bin), pack(&items, &bin));
        }
    }
}
