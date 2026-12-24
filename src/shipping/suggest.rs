//! `gnerkulfloot shipping suggest-boxes`: which box sizes to have made. Boxes
//! made to measure cost little more than stock ones, and couriers charge by
//! size, so the right few sizes for the shop's own baskets save on every
//! parcel.
//!
//! Sample baskets come from the catalogue (every variant alone and every pair)
//! and from past orders, which count for more. Each basket that would go in a
//! box gets the tightest box around it, plus padding; from those, [`suggest`]
//! picks the sizes that make all the baskets cheapest to send together.

use std::fmt::Write;

use sqlx::PgConnection;
use uuid::Uuid;

use super::{
    Size,
    packing::{self, BOX_WALLS_MM, Item, fit},
};
use crate::catalog::products::Packing;

/// How much a past order counts against a made-up basket.
const PAST_ORDER_WEIGHT: u32 = 3;
/// Every pair of variants is a sample, up to this many variants.
const MAX_PAIRED: usize = 60;
const PAST_ORDERS: i64 = 500;
/// Above this many combinations, pick sizes one at a time instead of trying
/// every set.
const EXHAUSTIVE_LIMIT: u64 = 200_000;
/// What a parcel's own fee is worth in weight: couriers charge a few kilos'
/// worth just to take a parcel, so two parcels cost more than one of both.
const PARCEL_FEE_G: i64 = 3000;
/// What sending a fragile item with no box costs on top: it shouldn't be.
const UNBOXED_G: i64 = 10_000;
/// Sizes tried at most, the ones the most baskets want. Each is checked
/// against every basket, which is the slow part.
const MAX_CANDIDATES: usize = 300;

/// A set of items that's sent together, and how much it counts.
#[derive(Clone, Debug)]
pub struct Basket {
    /// Every unit in it, wrapped as at checkout.
    pub items: Vec<Item>,
    /// How much it counts towards the choice: 1 for a made-up basket, more
    /// for a real past order.
    pub weight: u32,
}

/// One box size to have made, inside, and how many baskets would go in it
/// (each counted by its weight).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Suggested {
    /// Inside size, padding included.
    pub inside: Size,
    /// The baskets it would take, each counted by its weight.
    pub baskets: u32,
}

/// The result of [`suggest`]: the sizes and what sending with them costs.
/// Print it with [`render`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Suggestion {
    /// Smallest first.
    pub boxes: Vec<Suggested>,
    /// Baskets cheaper to send in several of these boxes than in one.
    pub split: u32,
    /// Baskets with something fragile that none of these takes.
    pub unboxed: u32,
    /// What sending every basket costs, counted by weight: what each parcel
    /// is charged as (by weight or size), plus [`PARCEL_FEE_G`] for each.
    pub cost_g: i64,
    /// Baskets left out because something in them isn't measured.
    pub unmeasured: u32,
}

/// What a parcel of `items` in a box of `inside` costs.
fn in_box(items: &[&Item], inside: Size) -> i64 {
    let weight: i64 = items.iter().map(|i| i64::from(i.weight_g.max(0))).sum();
    let outside = Size::new(
        inside.length_mm + BOX_WALLS_MM,
        inside.width_mm + BOX_WALLS_MM,
        inside.height_mm + BOX_WALLS_MM,
    );
    PARCEL_FEE_G + weight.max(outside.volumetric_weight_g())
}

/// How a basket goes with `set` of the candidates: the cheapest one box
/// that takes it all, or split up when that's cheaper (or there's none).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Sent {
    /// (cost, candidate)
    Whole(i64, usize),
    /// (cost, something fragile had no box)
    Split(i64, bool),
}

impl Sent {
    fn cost(self) -> i64 {
        match self {
            Sent::Whole(c, _) | Sent::Split(c, _) => c,
        }
    }
}

/// Whether `outer` is at least as big as `inner` every way, turned to match.
fn dominates(outer: Size, inner: Size) -> bool {
    let (o, i) = (packing::longest_first(outer), packing::longest_first(inner));
    o.length_mm >= i.length_mm && o.width_mm >= i.width_mm && o.height_mm >= i.height_mm
}

/// The smallest room `sizes` pack into, of a few shapes tried: in a row, and
/// in boxes about as wide as they are long.
fn packed_extent(sizes: &[Size]) -> Option<Size> {
    let sorted: Vec<Size> = sizes.iter().map(|s| packing::longest_first(*s)).collect();
    let row = Size::new(
        sorted.iter().map(|s| s.length_mm).sum::<i32>(),
        sorted.iter().map(|s| s.width_mm).max()?,
        sorted.iter().map(|s| s.height_mm).max()?,
    );
    let volume: i64 = sizes.iter().map(Size::volume_mm3).sum();
    let longest = sorted.iter().map(|s| s.length_mm).max()?;
    let mut shapes = vec![row];
    for room in [1.3, 2.0] {
        // A cube with `room` times the volume. Volumes are under 2^35 mm³
        // (3 m a side), exact as f64, and the side fits an i32 easily.
        #[expect(
            clippy::cast_precision_loss,
            clippy::cast_possible_truncation,
            reason = "volumes and sides are far inside both types' exact ranges"
        )]
        let side = ((volume as f64 * room).cbrt().ceil() as i32).max(longest);
        shapes.push(Size::new(side, side, side));
    }
    shapes
        .into_iter()
        .filter_map(|bin| {
            let f = fit::pack(sizes, &bin);
            f.all_placed(sizes.len()).then_some(f.extent)
        })
        .min_by_key(|e| (e.volume_mm3(), *e))
}

/// The items of `basket` that go in a box, if it's worth one: something
/// fragile, or several things that could share.
fn boxed(basket: &Basket) -> Option<Vec<&Item>> {
    let items: Vec<&Item> = basket.items.iter().filter(|i| i.packing != Packing::Satchel).collect();
    let worth = items.iter().any(|i| i.packing == Packing::RequiresBox) || items.len() >= 2;
    worth.then_some(items)
}

/// Picks `count` box sizes for `baskets`, each padded by `padding_mm` on
/// every measurement. The same baskets give the same sizes.
#[must_use]
pub fn suggest(baskets: &[Basket], count: usize, padding_mm: i32) -> Suggestion {
    choose(baskets, count, padding_mm, EXHAUSTIVE_LIMIT)
}

#[expect(
    clippy::too_many_lines,
    reason = "one search; its closures share the cost tables built at the top"
)]
fn choose(baskets: &[Basket], count: usize, padding_mm: i32, exhaustive_limit: u64) -> Suggestion {
    let mut unmeasured = 0;
    // (weight, items, tightest box, packed extent)
    let mut prepared: Vec<(u32, Vec<&Item>, Size, Size)> = Vec::new();
    for b in baskets {
        let Some(items) = boxed(b) else { continue };
        if items.iter().any(|i| i.size.is_none()) {
            unmeasured += b.weight;
            continue;
        }
        let sizes: Vec<Size> = items.iter().map(|i| i.size()).collect();
        let Some(e) = packed_extent(&sizes) else { continue };
        // Box makers work in whole centimetres.
        let cm = |mm: i32| (mm + padding_mm + 9) / 10 * 10;
        let tight = packing::longest_first(Size::new(cm(e.length_mm), cm(e.width_mm), cm(e.height_mm)));
        prepared.push((b.weight, items, tight, e));
    }
    let mut wanted: Vec<(Size, u32)> = Vec::new();
    for (w, _, tight, _) in &prepared {
        match wanted.iter_mut().find(|(s, _)| s == tight) {
            Some((_, n)) => *n += w,
            None => wanted.push((*tight, *w)),
        }
    }
    wanted.sort_by_key(|(s, n)| (std::cmp::Reverse(*n), s.volume_mm3(), *s));
    wanted.truncate(MAX_CANDIDATES);
    let mut candidates: Vec<Size> = wanted.into_iter().map(|(s, _)| s).collect();
    candidates.sort_by_key(|s| (s.volume_mm3(), *s));
    // What each candidate charges for each basket whole, and for each of its
    // items alone, when it takes them.
    let whole: Vec<Vec<Option<i64>>> = candidates
        .iter()
        .map(|c| {
            prepared
                .iter()
                // As big as the basket packed, every way. The packer might fit
                // it in less, but a suggestion that errs roomy is safe.
                .map(|(_, items, _, extent)| dominates(*c, *extent).then(|| in_box(items, *c)))
                .collect()
        })
        .collect();
    let alone: Vec<Vec<Vec<Option<i64>>>> = candidates
        .iter()
        .map(|c| {
            prepared
                .iter()
                .map(|(_, items, ..)| {
                    items
                        .iter()
                        .map(|i| dominates(*c, i.size()).then(|| in_box(&[*i], *c)))
                        .collect()
                })
                .collect()
        })
        .collect();
    // An item with no box: at its own size, and dearer if it's fragile.
    let own: Vec<Vec<(i64, bool)>> = prepared
        .iter()
        .map(|(_, items, ..)| {
            items
                .iter()
                .map(|i| {
                    let cost = PARCEL_FEE_G + i64::from(i.weight_g.max(0)).max(i.size().volumetric_weight_g());
                    let fragile = i.packing == Packing::RequiresBox;
                    (if fragile { cost + UNBOXED_G } else { cost }, fragile)
                })
                .collect()
        })
        .collect();
    // Each choice is one more way to send a basket, never one less, so more
    // sizes never cost more.
    let sendings = |set: &[usize]| -> Vec<Sent> {
        (0..prepared.len())
            .map(|b| {
                let mut split = 0;
                let mut unboxed = false;
                for (i, (own_cost, fragile)) in own[b].iter().enumerate() {
                    if let Some(cost) = set.iter().filter_map(|&c| alone[c][b][i]).min() {
                        split += cost;
                    } else {
                        split += own_cost;
                        unboxed |= fragile;
                    }
                }
                set.iter()
                    .filter_map(|&c| whole[c][b].map(|cost| Sent::Whole(cost, c)))
                    .filter(|w| w.cost() <= split)
                    .min()
                    .unwrap_or(Sent::Split(split, unboxed))
            })
            .collect()
    };
    let total = |set: &[usize]| -> i64 {
        sendings(set)
            .iter()
            .zip(&prepared)
            .map(|(s, (w, ..))| i64::from(*w) * s.cost())
            .sum()
    };

    let k = count.min(candidates.len());
    let set = if combinations(candidates.len() as u64, k as u64) <= exhaustive_limit {
        let mut best: Option<(i64, Vec<usize>)> = None;
        each_combination(candidates.len(), k, &mut |set| {
            let t = total(set);
            if best.as_ref().is_none_or(|(b, _)| t < *b) {
                best = Some((t, set.to_vec()));
            }
        });
        best.map(|(_, s)| s).unwrap_or_default()
    } else {
        // One at a time, each time the size that saves most.
        let mut set: Vec<usize> = Vec::new();
        for _ in 0..k {
            let next = (0..candidates.len()).filter(|c| !set.contains(c)).min_by_key(|&c| {
                let mut with = set.clone();
                with.push(c);
                (total(&with), c)
            });
            set.extend(next);
        }
        set.sort_unstable();
        set
    };

    let mut used = vec![0u32; candidates.len()];
    let (mut split, mut unboxed) = (0, 0);
    for (s, (w, ..)) in sendings(&set).into_iter().zip(&prepared) {
        match s {
            Sent::Whole(_, c) => used[c] += w,
            Sent::Split(_, fragile) => {
                split += w;
                if fragile {
                    unboxed += w;
                }
            }
        }
    }
    Suggestion {
        boxes: set
            .iter()
            .map(|&c| Suggested {
                inside: candidates[c],
                baskets: used[c],
            })
            .collect(),
        split,
        unboxed,
        cost_g: total(&set),
        unmeasured,
    }
}

fn combinations(n: u64, k: u64) -> u64 {
    (0..k).fold(1u64, |acc, i| acc.saturating_mul(n - i) / (i + 1))
}

/// Calls `f` with every `k`-subset of `0..n`, in order.
fn each_combination(n: usize, k: usize, f: &mut impl FnMut(&[usize])) {
    fn go(start: usize, n: usize, k: usize, set: &mut Vec<usize>, f: &mut impl FnMut(&[usize])) {
        if set.len() == k {
            f(set);
            return;
        }
        for i in start..n {
            if n - i < k - set.len() {
                break;
            }
            set.push(i);
            go(i + 1, n, k, set, f);
            set.pop();
        }
    }
    go(0, n, k, &mut Vec::with_capacity(k), f);
}

/// Sample baskets: every active variant alone and every pair of them (the
/// first [`MAX_PAIRED`]), and the shop's recent paid orders. Things that need
/// a box get the shop's wrapping allowance, as at checkout.
///
/// # Errors
/// Only database errors.
pub async fn samples(conn: &mut PgConnection) -> Result<Vec<Basket>, sqlx::Error> {
    let wrap_mm = super::settings::load(&mut *conn).await?.wrap_allowance_mm;
    let rows = sqlx::query!(
        r#"SELECT s.id, s.name, s.weight_g, s.length_mm, s.width_mm, s.height_mm, p.name AS product_name,
                  p.packing AS "packing: Packing"
           FROM skus s JOIN products p ON p.id = s.product_id
           WHERE s.active AND p.status = 'active' ORDER BY p.name, s.position, s.id"#
    )
    .fetch_all(&mut *conn)
    .await?;
    let mut items: Vec<Item> = rows
        .into_iter()
        .map(|r| Item {
            sku_id: r.id,
            name: if r.name.is_empty() {
                r.product_name
            } else {
                format!("{} ({})", r.product_name, r.name)
            },
            packing: r.packing,
            size: match (r.length_mm, r.width_mm, r.height_mm) {
                (Some(l), Some(w), Some(h)) => Some(Size::new(l, w, h)),
                _ => None,
            },
            weight_g: r.weight_g,
        })
        .collect();
    packing::wrap(&mut items, wrap_mm);
    let mut baskets: Vec<Basket> = items
        .iter()
        .map(|i| Basket {
            items: vec![i.clone()],
            weight: 1,
        })
        .collect();
    let paired = &items[..items.len().min(MAX_PAIRED)];
    for (n, a) in paired.iter().enumerate() {
        for b in &paired[n..] {
            baskets.push(Basket {
                items: vec![a.clone(), b.clone()],
                weight: 1,
            });
        }
    }
    let lines = sqlx::query!(
        "SELECT l.order_id, l.sku_id, l.quantity FROM order_lines l
         WHERE l.order_id IN (SELECT id FROM orders WHERE status IN ('paid', 'fulfilled')
                              ORDER BY created_at DESC LIMIT $1)
         ORDER BY l.order_id, l.position",
        PAST_ORDERS
    )
    .fetch_all(&mut *conn)
    .await?;
    // Lines come grouped by order; each order's become one basket.
    let past = |items| Basket {
        items,
        weight: PAST_ORDER_WEIGHT,
    };
    let mut order: Option<Uuid> = None;
    let mut current: Vec<Item> = Vec::new();
    for l in lines {
        if order != Some(l.order_id) {
            if order.is_some() {
                baskets.push(past(std::mem::take(&mut current)));
            }
            order = Some(l.order_id);
        }
        let Some(item) = items.iter().find(|i| i.sku_id == l.sku_id) else {
            continue;
        };
        for _ in 0..l.quantity.max(0) {
            current.push(item.clone());
        }
    }
    if order.is_some() {
        baskets.push(past(current));
    }
    // Too big to pack quickly, as at checkout.
    baskets.retain(|b| !b.items.is_empty() && b.items.len() <= packing::MAX_PACKED_UNITS);
    Ok(baskets)
}

/// A plain-text report of a suggestion.
#[must_use]
pub fn render(s: &Suggestion) -> String {
    let cm = |mm: i32| format!("{:.1}", f64::from(mm) / 10.0);
    let mut out = String::new();
    if s.boxes.is_empty() {
        let _ = writeln!(
            out,
            "Nothing needs a box yet: measure the products that do, and say how they ship."
        );
    } else {
        let _ = writeln!(out, "{:<6} {:>22}  {:>8}", "Box", "Inside (cm)", "Baskets");
        for (n, b) in s.boxes.iter().enumerate() {
            let i = b.inside;
            let _ = writeln!(
                out,
                "{:<6} {:>22}  {:>8}",
                n + 1,
                format!("{} × {} × {}", cm(i.length_mm), cm(i.width_mm), cm(i.height_mm)),
                b.baskets
            );
        }
        let _ = writeln!(
            out,
            "\nSending every basket once costs about {:.1} kg, as couriers charge (each parcel's fee counted as {} kg).",
            super::kilograms(s.cost_g),
            PARCEL_FEE_G / 1000
        );
    }
    if s.split > 0 {
        let _ = writeln!(out, "{} baskets go cheaper in more than one parcel.", s.split);
    }
    if s.unboxed > 0 {
        let _ = writeln!(
            out,
            "{} of them have something fragile that fits none of these boxes: try more sizes.",
            s.unboxed
        );
    }
    if s.unmeasured > 0 {
        let _ = writeln!(
            out,
            "{} baskets were left out: something in them has no size.",
            s.unmeasured
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn item(n: u128, packing: Packing, size: [i32; 3], weight_g: i32) -> Item {
        Item {
            sku_id: Uuid::from_u128(n),
            name: format!("item {n}"),
            packing,
            size: Some(Size::new(size[0], size[1], size[2])),
            weight_g,
        }
    }

    fn basket(items: Vec<Item>) -> Basket {
        Basket { items, weight: 1 }
    }

    #[test]
    fn mugs_and_canisters_get_snug_boxes() {
        let mug = item(1, Packing::RequiresBox, [110, 80, 80], 150);
        let canister = item(2, Packing::RequiresBox, [100, 100, 140], 250);
        let knife = item(3, Packing::Satchel, [300, 100, 30], 200);
        let baskets = vec![
            basket(vec![mug.clone()]),
            basket(vec![mug.clone(), mug.clone()]),
            basket(vec![canister.clone(), mug.clone()]),
            // The knife goes in a flyer, so this is the mug's basket.
            basket(vec![knife.clone(), mug.clone()]),
            // Nothing for a box.
            basket(vec![knife]),
        ];
        let one = suggest(&baskets, 1, 20);
        assert_eq!(one.boxes.len(), 1);
        assert_eq!((one.split, one.unboxed), (0, 0), "one box big enough for all: {one:?}");
        assert_eq!(one.boxes[0].baskets, 4);
        let three = suggest(&baskets, 3, 20);
        assert_eq!(three.boxes.len(), 3);
        assert_eq!(three.boxes[0].inside, Size::new(130, 100, 100), "a mug, with 2 cm");
        let odd = suggest(
            &[basket(vec![item(4, Packing::RequiresBox, [111, 81, 79], 100)])],
            1,
            20,
        );
        assert_eq!(odd.boxes[0].inside, Size::new(140, 110, 100), "rounded up to whole cm");
        assert!(three.cost_g < one.cost_g);
        assert!(render(&three).contains("13.0 × 10.0 × 10.0"));
    }

    #[test]
    fn unmeasured_baskets_are_left_out() {
        let mut mug = item(1, Packing::RequiresBox, [110, 80, 80], 150);
        mug.size = None;
        let s = suggest(&[basket(vec![mug])], 2, 20);
        assert_eq!((s.boxes.len(), s.unmeasured), (0, 1));
        assert!(render(&s).contains("no size"));
    }

    fn arbitrary_basket() -> impl Strategy<Value = Basket> {
        let one =
            (1u128..6, 0usize..3, 30..300i32, 30..300i32, 30..200i32, 50..2000i32).prop_map(|(n, p, l, w, h, g)| {
                item(
                    n,
                    [Packing::Satchel, Packing::PreBoxed, Packing::RequiresBox][p],
                    [l, w, h],
                    g,
                )
            });
        (prop::collection::vec(one, 1..4), 1u32..4).prop_map(|(items, weight)| Basket { items, weight })
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn more_sizes_never_cost_more(baskets in prop::collection::vec(arbitrary_basket(), 1..10)) {
            let mut last = i64::MAX;
            for count in 1..5 {
                let s = suggest(&baskets, count, 20);
                prop_assert!(s.cost_g <= last, "{count} sizes cost more: {s:?}");
                last = s.cost_g;
                // Picking one at a time never beats trying every set.
                let greedy = choose(&baskets, count, 20, 0);
                prop_assert!(s.cost_g <= greedy.cost_g);
            }
        }

        #[test]
        fn with_a_size_per_basket_nothing_fragile_goes_without(baskets in prop::collection::vec(arbitrary_basket(), 1..10)) {
            let s = suggest(&baskets, baskets.len(), 20);
            prop_assert_eq!(s.unboxed, 0);
            // Every basket worth a box is counted once.
            let boxed: u32 = baskets.iter().filter(|b| boxed(b).is_some()).map(|b| b.weight).sum();
            prop_assert_eq!(s.boxes.iter().map(|b| b.baskets).sum::<u32>() + s.split, boxed);
        }
    }
}
