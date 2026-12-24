//! Working out which parcels an order goes in. Pure: it takes the items and
//! the shop's flyers and boxes, and gives back the ways worth pricing.
//!
//! Couriers charge each parcel by the greater of its weight and its
//! volumetric weight (L × W × H in cm ÷ 5000), plus a fee per parcel, so the
//! cheapest packing isn't always one parcel or always the smallest. Rather
//! than guess, [`plans`] builds a few sensible ways (flyers and boxes kept
//! apart, flyers taking what they can, everything in boxes…) and the carrier's
//! prices decide between them. Every plan puts every item in exactly one parcel.

pub mod fit;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{
    Size,
    packagings::{Packaging, PackagingKind},
};
use crate::catalog::products::Packing;

/// Couriers measure a box from the outside: this much is added to each side
/// of its inside size for the cardboard.
pub(crate) const BOX_WALLS_MM: i32 = 10;
/// A flyer hugs what's in it; this much is added to each side for its seams.
const FLYER_SLACK_MM: i32 = 10;
/// How full a flyer is tried, as a thickness, up to its own limit.
const FLYER_THICKNESSES_MM: [i32; 8] = [20, 40, 60, 80, 100, 120, 150, 200];
/// Packed as if it took no room until someone measures it.
const UNMEASURED: Size = Size::new(1, 1, 1);
/// A basket of more than this many units is a big order: staff check its
/// parcels before booking.
pub const MAX_PACKED_UNITS: usize = 20;
/// The 3D packer's time grows steeply with the number of items, and anyone can
/// ask for a quote. Past this many units, items are grouped by SKU and
/// stacked first ([`fill_many`]).
const GROUP_OVER: usize = 8;
/// The most units the 3D packer is given at once.
const PACK_BATCH: usize = 8;
/// The heaviest parcel when the shop hasn't said: most couriers EasyParcel
/// offers take 30 kg or more.
pub const DEFAULT_MAX_PARCEL_G: i32 = 30_000;

/// One unit of something to pack.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    /// The SKU it's a unit of; parcels list their contents by it.
    pub sku_id: Uuid,
    /// Names its parcel when it's sent in its own box, e.g. "Wok (32 cm)".
    pub name: String,
    /// How it travels: soft, in its own box, or needing one of the shop's.
    pub packing: Packing,
    /// As sold; `None` if nobody has measured it, and then packed as if it
    /// took no room. Run [`wrap`] before packing.
    pub size: Option<Size>,
    /// One unit's weight in grams.
    pub weight_g: i32,
}

impl Item {
    pub(crate) fn size(&self) -> Size {
        self.size.unwrap_or(UNMEASURED)
    }
}

/// Grows things that need a box by `wrap_mm` on every side, for the bubble
/// wrap or paper around them, so they're packed at the room they really
/// take. Others go as they're measured: in their own box, or soft.
pub fn wrap(items: &mut [Item], wrap_mm: i32) {
    for item in items.iter_mut().filter(|i| i.packing == Packing::RequiresBox) {
        if let Some(s) = &mut item.size {
            *s = Size::new(
                s.length_mm + 2 * wrap_mm,
                s.width_mm + 2 * wrap_mm,
                s.height_mm + 2 * wrap_mm,
            );
        }
    }
}

/// What a parcel is.
#[derive(
    Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash, sqlx::Type, utoipa::ToSchema,
)]
#[sqlx(type_name = "text", rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum ParcelKind {
    /// One of the shop's flyers.
    Satchel,
    /// One of the shop's boxes.
    Box,
    /// Something sent in its own box, with the label on it.
    OwnBox,
}

/// How many of one SKU are in a parcel.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash, utoipa::ToSchema)]
pub struct ParcelLine {
    /// A SKU on the order.
    pub sku_id: Uuid,
    /// How many units of it, at least 1.
    pub quantity: i32,
}

/// One parcel to send: what it's packed in, its size and weight as a courier
/// measures them, and what's inside.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash, utoipa::ToSchema)]
pub struct Parcel {
    /// Flyer, box, or the item's own box.
    pub kind: ParcelKind,
    /// The flyer or box; `null` for something sent in its own box.
    pub packaging_id: Option<Uuid>,
    /// e.g. "Flyer L (A3)", or the item's name when it's sent in its own box.
    pub name: String,
    /// Outside, longest side first.
    pub size: Size,
    /// Contents and packaging, in grams.
    pub weight_g: i32,
    /// What's inside, one line per SKU.
    pub contents: Vec<ParcelLine>,
}

impl Parcel {
    /// What a courier charges it as: its weight or its volumetric weight,
    /// whichever is more.
    #[must_use]
    pub fn chargeable_weight_g(&self) -> i64 {
        i64::from(self.weight_g).max(self.size.volumetric_weight_g())
    }
}

/// One way to pack an order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    /// Every item of the order is in exactly one of these.
    pub parcels: Vec<Parcel>,
}

impl Plan {
    /// The parcels' chargeable weights added up, in grams: roughly what a
    /// courier charges by, ignoring its fee per parcel.
    pub fn chargeable_weight_g(&self) -> i64 {
        self.parcels.iter().map(Parcel::chargeable_weight_g).sum()
    }
}

/// Packs sizes into a container: [`fit::pack`], or [`fit::pack_quick`].
type Packer = fn(&[Size], &Size) -> fit::Fit;

/// Somewhere items can go: a box, or a flyer filled to one thickness.
struct Container<'a> {
    packaging: &'a Packaging,
    inside: Size,
    /// A flyer is as big as what's in it; a box is as big as the box.
    hugs: bool,
    /// The most it may weigh, packaging included: its own limit or the
    /// shop's heaviest parcel, whichever is less.
    max_g: i64,
}

impl Container<'_> {
    fn holds_weight(&self, contents_g: i64) -> bool {
        contents_g + i64::from(self.packaging.weight_g) <= self.max_g
    }

    fn takes(&self, items: &[&Item], pack: Packer) -> Option<fit::Fit> {
        if !self.holds_weight(weight(items)) {
            return None;
        }
        // Cheap reasons it can't, before asking the packer: too much volume,
        // or something too big to go in however it's turned.
        let volume: i64 = items.iter().map(|i| i.size().volume_mm3()).sum();
        if volume > self.inside.volume_mm3() || !items.iter().all(|i| self.fits_alone(i.size())) {
            return None;
        }
        let sizes: Vec<Size> = items.iter().map(|i| i.size()).collect();
        let fit = pack(&sizes, &self.inside);
        fit.all_placed(items.len()).then_some(fit)
    }

    /// Whether `size` goes in on its own, turned to suit.
    fn fits_alone(&self, size: Size) -> bool {
        let (a, b) = (longest_first(size), longest_first(self.inside));
        a.length_mm <= b.length_mm && a.width_mm <= b.width_mm && a.height_mm <= b.height_mm
    }

    fn parcel(&self, items: &[&Item], extent: Size) -> Parcel {
        let outside = if self.hugs {
            grow(extent, FLYER_SLACK_MM)
        } else {
            grow(self.inside, BOX_WALLS_MM)
        };
        Parcel {
            kind: match self.packaging.kind {
                PackagingKind::Satchel => ParcelKind::Satchel,
                PackagingKind::Box => ParcelKind::Box,
            },
            packaging_id: Some(self.packaging.id),
            name: self.packaging.name.clone(),
            size: longest_first(outside),
            weight_g: clamp_g(weight(items) + i64::from(self.packaging.weight_g)),
            contents: contents(items),
        }
    }
}

fn grow(s: Size, by: i32) -> Size {
    Size::new(s.length_mm + by, s.width_mm + by, s.height_mm + by)
}

pub(crate) fn longest_first(s: Size) -> Size {
    let mut d = [s.length_mm, s.width_mm, s.height_mm];
    d.sort_unstable_by(|a, b| b.cmp(a));
    Size::new(d[0], d[1], d[2])
}

fn weight(items: &[&Item]) -> i64 {
    items.iter().map(|i| i64::from(i.weight_g.max(0))).sum()
}

fn clamp_g(g: i64) -> i32 {
    i32::try_from(g).unwrap_or(i32::MAX)
}

/// Lines in the order the items came, one per SKU.
fn contents(items: &[&Item]) -> Vec<ParcelLine> {
    let mut lines: Vec<ParcelLine> = Vec::new();
    for i in items {
        match lines.iter_mut().find(|l| l.sku_id == i.sku_id) {
            Some(l) => l.quantity += 1,
            None => lines.push(ParcelLine {
                sku_id: i.sku_id,
                quantity: 1,
            }),
        }
    }
    lines
}

fn own_box(item: &Item) -> Parcel {
    Parcel {
        kind: ParcelKind::OwnBox,
        packaging_id: None,
        name: item.name.clone(),
        size: longest_first(item.size()),
        weight_g: item.weight_g.max(0),
        contents: contents(&[item]),
    }
}

/// Every way the active `packagings` of `kind` can be filled, smallest first,
/// none heavier than `max_parcel_g`.
fn containers(packagings: &[Packaging], kind: PackagingKind, max_parcel_g: i32) -> Vec<Container<'_>> {
    let mut found = Vec::new();
    for p in packagings.iter().filter(|p| p.kind == kind && p.active) {
        let max_g = i64::from(p.max_weight_g.map_or(max_parcel_g, |m| m.min(max_parcel_g)));
        match kind {
            PackagingKind::Box => found.push(Container {
                packaging: p,
                inside: p.size,
                hugs: false,
                max_g,
            }),
            PackagingKind::Satchel => {
                let long = p.size.length_mm.max(p.size.width_mm);
                let short = p.size.length_mm.min(p.size.width_mm);
                let max = p.size.height_mm;
                let mut thicknesses: Vec<i32> = FLYER_THICKNESSES_MM.iter().copied().filter(|t| *t < max).collect();
                thicknesses.push(max);
                // Filled thicker, a flyer loses that much off its length and width.
                for t in thicknesses.into_iter().filter(|t| *t < short) {
                    found.push(Container {
                        packaging: p,
                        inside: Size::new(long - t, short - t, t),
                        hugs: true,
                        max_g,
                    });
                }
            }
        }
    }
    found.sort_by_key(|c| (c.inside.volume_mm3(), c.packaging.position, c.packaging.id));
    found
}

/// Packs `items` into as few, as small, of `containers` as it can. Anything no
/// container takes on its own is sent in its own box.
fn fill(items: &[&Item], containers: &[Container], pack: Packer) -> Vec<Parcel> {
    let mut parcels = Vec::new();
    let mut left: Vec<&Item> = Vec::with_capacity(items.len());
    for &item in items {
        if containers
            .iter()
            .any(|c| c.fits_alone(item.size()) && c.holds_weight(i64::from(item.weight_g.max(0))))
        {
            left.push(item);
        } else {
            parcels.push(own_box(item));
        }
    }
    while let Some(biggest) = (0..left.len()).max_by_key(|&i| (left[i].size().volume_mm3(), std::cmp::Reverse(i))) {
        // Only items some container takes were kept in `left`, so this always
        // finds one; if it ever didn't, own boxes are still a real way to send.
        let Some(roomiest) = containers
            .iter()
            .rev()
            .find(|c| c.takes(&[left[biggest]], pack).is_some())
        else {
            parcels.extend(left.iter().map(|item| own_box(item)));
            break;
        };
        let sizes: Vec<Size> = left.iter().map(|i| i.size()).collect();
        let packed = pack(&sizes, &roomiest.inside);
        // Everything left fits the roomiest, so look for the smallest that
        // holds it all. Each try costs a pack, so only then.
        if packed.all_placed(left.len())
            && roomiest.holds_weight(weight(&left))
            && let Some(p) = smallest_holding(&left, containers, pack)
        {
            parcels.push(p);
            break;
        }
        // Too much for any one: fill the roomiest that takes the biggest item
        // as full as it goes, then go again with the rest.
        let mut by_volume = packed.placed.clone();
        by_volume.sort_by_key(|&i| (std::cmp::Reverse(left[i].size().volume_mm3()), i));
        let mut group: Vec<usize> = Vec::new();
        let mut carried = 0;
        for i in by_volume {
            let w = i64::from(left[i].weight_g.max(0));
            if roomiest.holds_weight(carried + w) {
                carried += w;
                group.push(i);
            }
        }
        if group.is_empty() {
            group.push(biggest);
        }
        group.sort_unstable();
        let chosen: Vec<&Item> = group.iter().map(|&i| left[i]).collect();
        let parcel = smallest_holding(&chosen, containers, pack).unwrap_or_else(|| {
            // The packer placed these together already, so the roomiest holds them.
            let extent = packed
                .placed
                .iter()
                .zip(&packed.positions)
                .filter(|(i, _)| group.contains(i))
                .fold(Size::new(0, 0, 0), |e, (_, (at, s))| {
                    Size::new(
                        e.length_mm.max(at.length_mm + s.length_mm),
                        e.width_mm.max(at.width_mm + s.width_mm),
                        e.height_mm.max(at.height_mm + s.height_mm),
                    )
                });
            roomiest.parcel(&chosen, extent)
        });
        parcels.push(parcel);
        left = left
            .iter()
            .enumerate()
            .filter(|(i, _)| !group.contains(i))
            .map(|(_, item)| *item)
            .collect();
    }
    parcels
}

fn smallest_holding(items: &[&Item], containers: &[Container], pack: Packer) -> Option<Parcel> {
    containers
        .iter()
        .find_map(|c| c.takes(items, pack).map(|fit| c.parcel(items, fit.extent)))
}

/// [`fill`], for baskets of any size. Past [`GROUP_OVER`] units, each SKU
/// first fills the container that sends it cheapest per unit, as many times
/// as it's full; what's left is packed as usual, a batch at a time.
fn fill_many(items: &[&Item], containers: &[Container]) -> Vec<Parcel> {
    if items.len() <= GROUP_OVER {
        return fill(items, containers, fit::pack);
    }
    // One group per SKU, in the order they came.
    let mut groups: Vec<Vec<&Item>> = Vec::new();
    for &item in items {
        match groups.iter_mut().find(|g| g[0].sku_id == item.sku_id) {
            Some(g) => g.push(item),
            None => groups.push(vec![item]),
        }
    }
    let mut parcels = Vec::new();
    let mut left: Vec<&Item> = Vec::new();
    for group in groups {
        let Some((container, per, extent)) = fullest(group[0], group.len(), containers) else {
            left.extend(group);
            continue;
        };
        let mut chunks = group.chunks_exact(per);
        for chunk in chunks.by_ref() {
            parcels.push(container.parcel(chunk, extent));
        }
        let rest = chunks.remainder();
        // The rest stacked in the snuggest container that holds them all.
        match snuggest(rest, containers) {
            Some(p) => parcels.push(p),
            None => left.extend(rest),
        }
    }
    for batch in left.chunks(PACK_BATCH) {
        parcels.extend(fill(batch, containers, fit::pack_quick));
    }
    parcels
}

/// The container that sends `count` of `item` for the least chargeable
/// weight per unit when full, how many it holds, and the room they take.
/// Fewer than a container holds fill it only partly. `None` when no
/// container holds more than one.
fn fullest<'c, 'p>(
    item: &Item,
    count: usize,
    containers: &'c [Container<'p>],
) -> Option<(&'c Container<'p>, usize, Size)> {
    let item_g = i64::from(item.weight_g.max(0));
    let mut best: Option<(&Container, usize, Size, i64)> = None;
    for c in containers {
        let by_weight = if item_g == 0 {
            i64::MAX
        } else {
            (c.max_g - i64::from(c.packaging.weight_g)) / item_g
        };
        let most = usize::try_from(by_weight.min(i64::try_from(count).unwrap_or(i64::MAX))).unwrap_or(0);
        let Some((per, extent)) = stacked(item.size(), most, c.inside) else {
            continue;
        };
        if per < 2 {
            continue;
        }
        let units = vec![item; per];
        let charged = c.parcel(&units, extent).chargeable_weight_g();
        // Cheapest per unit; then the one holding more.
        let better = best.as_ref().is_none_or(|&(_, bp, _, bc)| {
            let (mine, theirs) = (i128::from(charged) * bp as i128, i128::from(bc) * per as i128);
            mine < theirs || (mine == theirs && per > bp)
        });
        if better {
            best = Some((c, per, extent, charged));
        }
    }
    best.map(|(c, per, extent, _)| (c, per, extent))
}

/// `units` of one SKU, stacked, in whichever container charges least for
/// them. `None` for fewer than two, or when none holds them all.
fn snuggest(units: &[&Item], containers: &[Container]) -> Option<Parcel> {
    let item = units.first()?;
    if units.len() < 2 {
        return None;
    }
    containers
        .iter()
        .filter(|c| c.holds_weight(weight(units)))
        .filter_map(|c| {
            let (n, extent) = stacked(item.size(), units.len(), c.inside)?;
            (n == units.len()).then(|| c.parcel(units, extent))
        })
        .min_by_key(Parcel::chargeable_weight_g)
}

/// Up to `most` of one size stacked in rows and layers in `inside`, turned
/// whichever way holds the most: how many, and the room they take. This is
/// how identical things are packed by hand, and it's instant where the 3D
/// packer takes seconds. `None` if not even one fits.
fn stacked(item: Size, most: usize, inside: Size) -> Option<(usize, Size)> {
    let [l, w, h] = [item.length_mm.max(1), item.width_mm.max(1), item.height_mm.max(1)];
    let turns = [[l, w, h], [l, h, w], [w, l, h], [w, h, l], [h, l, w], [h, w, l]];
    let room = [inside.length_mm, inside.width_mm, inside.height_mm];
    let mut best: Option<(usize, Size)> = None;
    for [a, b, c] in turns {
        let across = [room[0] / a, room[1] / b, room[2] / c].map(|n| usize::try_from(n).unwrap_or(0));
        let n = (across[0] * across[1] * across[2]).min(most);
        if n == 0 {
            continue;
        }
        // Fill a row, then a layer, then stack layers.
        let rows = n.div_ceil(across[0]);
        let layers = n.div_ceil(across[0] * across[1]);
        let side = |count: usize, d: i32| i32::try_from(count).unwrap_or(i32::MAX).saturating_mul(d);
        let extent = Size::new(side(n.min(across[0]), a), side(rows.min(across[1]), b), side(layers, c));
        let better = best
            .as_ref()
            .is_none_or(|&(bn, be)| n > bn || (n == bn && extent.volume_mm3() < be.volume_mm3()));
        if better {
            best = Some((n, extent));
        }
    }
    best
}

/// The ways worth pricing for `items` (one per unit), using the active
/// `packagings`. Empty only when there's nothing to pack.
///
/// - **As they are:** flyer items in flyers, boxed items in their own boxes,
///   fragile items in the shop's boxes.
/// - **Flyers take what they can:** boxed items that fit a flyer go in one.
/// - **Boxed items share:** flyer items in flyers, everything else in the
///   shop's boxes.
/// - **All in boxes.**
///
/// Without boxes, fragile items are sent at their own size: wrap them well.
/// No flyer or box is filled past `max_parcel_g`, packaging included; a
/// heavier item is sent in its own box.
#[must_use]
pub fn plans(items: &[Item], packagings: &[Packaging], max_parcel_g: i32) -> Vec<Plan> {
    if items.is_empty() {
        return Vec::new();
    }
    let flyers = containers(packagings, PackagingKind::Satchel, max_parcel_g);
    let boxes = containers(packagings, PackagingKind::Box, max_parcel_g);
    let only = |kinds: &[Packing]| -> Vec<&Item> { items.iter().filter(|i| kinds.contains(&i.packing)).collect() };
    let soft = only(&[Packing::Satchel]);
    let pre_boxed = only(&[Packing::PreBoxed]);
    let fragile = only(&[Packing::RequiresBox]);
    let everything: Vec<&Item> = items.iter().collect();
    let own = |xs: &[&Item]| -> Vec<Parcel> { xs.iter().map(|i| own_box(i)).collect() };

    // Packed once and shared: plans repeat them.
    let soft_in_flyers = fill_many(&soft, &flyers);
    let fragile_in_boxes = fill_many(&fragile, &boxes);
    let mut candidates = vec![[soft_in_flyers.clone(), own(&pre_boxed), fragile_in_boxes.clone()].concat()];
    let big = items.len() > MAX_PACKED_UNITS;
    // A big order is checked by staff anyway, so it gets the two plain
    // ways only: as they come, and everything in boxes.
    if !big {
        candidates.push(
            [
                fill_many(&only(&[Packing::Satchel, Packing::PreBoxed]), &flyers),
                fragile_in_boxes,
            ]
            .concat(),
        );
    }
    if !boxes.is_empty() && !big {
        candidates.push(
            [
                soft_in_flyers,
                fill_many(&only(&[Packing::PreBoxed, Packing::RequiresBox]), &boxes),
            ]
            .concat(),
        );
    }
    if !boxes.is_empty() {
        candidates.push(fill_many(&everything, &boxes));
    }
    let mut found: Vec<Plan> = Vec::new();
    for mut parcels in candidates {
        parcels.sort();
        let plan = Plan { parcels };
        if !found.contains(&plan) {
            found.push(plan);
        }
    }
    found
}

/// The plan most likely cheapest when there are no prices to compare: the
/// least chargeable weight, then the fewest parcels.
#[must_use]
pub fn best_guess(plans: &[Plan]) -> Option<&Plan> {
    plans.iter().min_by_key(|p| (p.chargeable_weight_g(), p.parcels.len()))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use proptest::prelude::*;

    use super::*;

    fn plans(items: &[Item], packagings: &[Packaging]) -> Vec<Plan> {
        super::plans(items, packagings, DEFAULT_MAX_PARCEL_G)
    }

    fn packaging(n: u128, kind: PackagingKind, name: &str, size: Size, max_weight_g: Option<i32>) -> Packaging {
        Packaging {
            id: Uuid::from_u128(n),
            kind,
            name: name.into(),
            size,
            max_weight_g,
            weight_g: 20,
            active: true,
            position: 0,
        }
    }

    fn flyers() -> Vec<Packaging> {
        vec![
            packaging(1, PackagingKind::Satchel, "Flyer L", Size::new(395, 295, 100), None),
            packaging(2, PackagingKind::Satchel, "Flyer XL", Size::new(498, 390, 150), None),
        ]
    }

    fn with_box() -> Vec<Packaging> {
        let mut p = flyers();
        p.push(packaging(
            3,
            PackagingKind::Box,
            "Box M",
            Size::new(300, 250, 200),
            Some(10_000),
        ));
        p
    }

    /// The shop's stock, sized from photos: replace with measurements.
    fn stock(name: &str) -> Item {
        let (n, packing, size, weight_g) = match name {
            "bottle" => (1, Packing::Satchel, Size::new(80, 80, 220), 350),
            "mug" => (2, Packing::RequiresBox, Size::new(110, 80, 80), 150),
            "canister" => (3, Packing::RequiresBox, Size::new(100, 100, 140), 250),
            "dining box" => (4, Packing::PreBoxed, Size::new(250, 190, 80), 700),
            "lunch box" => (5, Packing::PreBoxed, Size::new(180, 160, 240), 1000),
            "milk pan" => (6, Packing::PreBoxed, Size::new(380, 210, 110), 900),
            "egg pan" => (7, Packing::PreBoxed, Size::new(400, 220, 50), 800),
            "knife" => (8, Packing::Satchel, Size::new(300, 100, 30), 200),
            "wok" => (9, Packing::PreBoxed, Size::new(400, 400, 140), 2000),
            other => panic!("no {other}"),
        };
        Item {
            sku_id: Uuid::from_u128(n),
            name: name.into(),
            packing,
            size: Some(size),
            weight_g,
        }
    }

    fn basket(names: &[&str]) -> Vec<Item> {
        names.iter().map(|n| stock(n)).collect()
    }

    fn kinds(plan: &Plan) -> Vec<(ParcelKind, &str)> {
        plan.parcels.iter().map(|p| (p.kind, p.name.as_str())).collect()
    }

    #[test]
    fn a_boxed_bottle_goes_in_an_l_flyer() {
        let plans = plans(&basket(&["bottle"]), &flyers());
        assert_eq!(plans.len(), 1);
        let p = &plans[0].parcels[0];
        assert_eq!((p.kind, p.name.as_str()), (ParcelKind::Satchel, "Flyer L"));
        // The flyer hugs the bottle's box: measured from what's in it, not its flat size.
        assert_eq!(p.size, Size::new(230, 90, 90));
        assert_eq!(p.weight_g, 370, "bottle and flyer");
    }

    #[test]
    fn a_bottle_and_a_knife_share_a_flyer() {
        let plans = plans(&basket(&["bottle", "knife"]), &flyers());
        assert_eq!(kinds(&plans[0]), [(ParcelKind::Satchel, "Flyer L")]);
        assert_eq!(plans[0].parcels[0].contents.len(), 2);
    }

    #[test]
    fn mugs_go_at_their_own_size_until_there_is_a_box() {
        let mugs = basket(&["mug", "mug", "mug"]);
        let without = plans(&mugs, &flyers());
        assert_eq!(without.len(), 1);
        assert!(without[0].parcels.iter().all(|p| p.kind == ParcelKind::OwnBox));
        assert_eq!(without[0].parcels.len(), 3);

        let with = plans(&mugs, &with_box());
        let one_box = &with[0];
        assert_eq!(kinds(one_box), [(ParcelKind::Box, "Box M")]);
        assert_eq!(one_box.parcels[0].contents[0].quantity, 3);
        // Measured outside the cardboard.
        assert_eq!(one_box.parcels[0].size, Size::new(310, 260, 210));
    }

    #[test]
    fn a_wok_too_big_for_any_box_goes_in_its_own() {
        for plan in plans(&basket(&["wok", "mug", "mug"]), &with_box()) {
            let wok = plan
                .parcels
                .iter()
                .find(|p| p.contents[0].sku_id == stock("wok").sku_id)
                .unwrap();
            assert_eq!(wok.kind, ParcelKind::OwnBox);
            assert_eq!(wok.contents.len(), 1, "nothing rides with it");
        }
    }

    #[test]
    fn a_lunch_box_and_milk_pan_are_priced_apart_and_together() {
        let mut packagings = with_box();
        packagings.push(packaging(
            4,
            PackagingKind::Box,
            "Box L",
            Size::new(400, 300, 300),
            None,
        ));
        let plans = plans(&basket(&["lunch box", "milk pan"]), &packagings);
        let apart = plans
            .iter()
            .find(|p| p.parcels.len() == 2)
            .expect("each in its own box");
        assert!(apart.parcels.iter().all(|p| p.kind == ParcelKind::OwnBox));
        let together = plans.iter().find(|p| p.parcels.len() == 1).expect("both in one box");
        assert_eq!(kinds(together), [(ParcelKind::Box, "Box L")]);
        // A big box costs more in volumetric weight than two snug ones.
        assert!(together.chargeable_weight_g() > apart.chargeable_weight_g());
        assert_eq!(best_guess(&plans), Some(apart));
    }

    #[test]
    fn heavy_baskets_spill_into_another_flyer() {
        let light = vec![packaging(
            1,
            PackagingKind::Satchel,
            "Flyer L",
            Size::new(395, 295, 100),
            Some(1000),
        )];
        let plans = plans(&basket(&["bottle", "bottle", "bottle"]), &light);
        let parcels = &plans[0].parcels;
        assert_eq!(parcels.len(), 2);
        assert!(parcels.iter().all(|p| p.weight_g <= 1000));
        let units: i32 = parcels.iter().flat_map(|p| &p.contents).map(|l| l.quantity).sum();
        assert_eq!(units, 3);
    }

    #[test]
    fn unmeasured_things_still_ship_by_weight() {
        let mut shirt = stock("bottle");
        shirt.size = None;
        let plans = plans(&[shirt], &flyers());
        assert_eq!(plans[0].parcels[0].kind, ParcelKind::Satchel);
        assert_eq!(plans[0].parcels[0].chargeable_weight_g(), 370);
    }

    #[test]
    fn archived_packagings_are_left_alone() {
        let mut p = with_box();
        p[2].active = false;
        assert_eq!(plans(&basket(&["mug"]), &p)[0].parcels[0].kind, ParcelKind::OwnBox);
        assert!(plans(&[], &p).is_empty());
    }

    fn box_l() -> Vec<Packaging> {
        let mut p = with_box();
        p.push(packaging(
            4,
            PackagingKind::Box,
            "Box L",
            Size::new(400, 300, 300),
            None,
        ));
        p
    }

    fn units(plan: &Plan, sku: Uuid) -> i32 {
        plan.parcels
            .iter()
            .flat_map(|p| &p.contents)
            .filter(|l| l.sku_id == sku)
            .map(|l| l.quantity)
            .sum()
    }

    #[test]
    fn only_fragile_things_get_room_for_wrapping() {
        let mut items = basket(&["mug", "bottle", "wok"]);
        items[0].size = Some(Size::new(110, 80, 80));
        wrap(&mut items, 10);
        assert_eq!(items[0].size, Some(Size::new(130, 100, 100)), "the mug, all round");
        assert_eq!(items[1].size, stock("bottle").size, "soft things go as measured");
        assert_eq!(items[2].size, stock("wok").size, "so do things in their own box");
        // Wrapped mugs take more room, so fewer fit a box.
        let snug = plans(&vec![stock("mug"); 12], &with_box());
        let mut mugs = vec![stock("mug"); 12];
        wrap(&mut mugs, 10);
        let wrapped = plans(&mugs, &with_box());
        assert!(best_guess(&wrapped).unwrap().parcels.len() > best_guess(&snug).unwrap().parcels.len());
    }

    #[test]
    fn big_baskets_fill_real_boxes() {
        let mugs = vec![stock("mug"); 50];
        let started = std::time::Instant::now();
        let plans = plans(&mugs, &box_l());
        assert!(started.elapsed().as_millis() < 2000, "took {:?}", started.elapsed());
        for plan in &plans {
            assert_eq!(units(plan, stock("mug").sku_id), 50);
            for p in &plan.parcels {
                assert_eq!(p.kind, ParcelKind::Box, "{p:?}");
                assert!(p.packaging_id.is_some(), "a box the shop has");
            }
        }
        // Full boxes, not one box a mug.
        assert!(
            best_guess(&plans).unwrap().parcels.len() <= 4,
            "{:?}",
            plans[0].parcels.len()
        );
    }

    #[test]
    fn big_mixed_baskets_pack_every_item_once() {
        let mut items = vec![stock("mug"); 30];
        items.extend(vec![stock("bottle"); 25]);
        items.extend(vec![stock("knife"); 3]);
        items.push(stock("wok"));
        items.extend(vec![stock("canister"); 7]);
        let started = std::time::Instant::now();
        let plans = plans(&items, &box_l());
        assert!(started.elapsed().as_millis() < 3000, "took {:?}", started.elapsed());
        for plan in &plans {
            for (name, n) in [("mug", 30), ("bottle", 25), ("knife", 3), ("wok", 1), ("canister", 7)] {
                assert_eq!(units(plan, stock(name).sku_id), n, "{name}");
            }
        }
    }

    /// `n` different things, one of each, of every packing and many sizes.
    fn assorted(n: usize) -> Vec<Item> {
        let packings = [Packing::Satchel, Packing::PreBoxed, Packing::RequiresBox];
        (0..n)
            .map(|i| {
                let k = i32::try_from(i).unwrap();
                Item {
                    sku_id: Uuid::from_u128(1000 + i as u128),
                    name: format!("thing {i}"),
                    packing: packings[i % 3],
                    size: Some(Size::new(60 + k * 37 % 240, 40 + k * 53 % 160, 20 + k * 29 % 120)),
                    weight_g: 100 + k * 71 % 900,
                }
            })
            .collect()
    }

    /// Anyone can ask for a quote, so no basket checkout allows may be slow
    /// to pack. Timed in release builds only.
    #[test]
    #[cfg_attr(debug_assertions, ignore = "timing needs a release build")]
    fn no_basket_is_slow_to_pack() {
        let shop = box_l();
        let mut mixed = basket(&[
            "mug",
            "bottle",
            "knife",
            "canister",
            "dining box",
            "lunch box",
            "milk pan",
        ]);
        mixed = mixed.into_iter().cycle().take(19).collect();
        for (what, items) in [
            ("100 different", assorted(100)),
            ("19 mixed", mixed),
            ("20 different", assorted(20)),
        ] {
            // The fastest of three, so other tests running alongside don't fail it.
            let took = (0..3)
                .map(|_| {
                    let started = std::time::Instant::now();
                    std::hint::black_box(super::plans(&items, &shop, DEFAULT_MAX_PARCEL_G));
                    started.elapsed()
                })
                .min()
                .expect("three runs");
            eprintln!("{what}: {took:?}");
            // About 0.2 s alone, a fifth of a core at the quotes tier's 60 a
            // minute; headroom for tests running alongside.
            assert!(took.as_millis() < 500, "{what} took {took:?}");
        }
    }

    #[test]
    fn no_parcel_is_heavier_than_the_shop_allows() {
        let pans = vec![stock("dining box"); 12];
        for plan in super::plans(&pans, &box_l(), 3000) {
            for p in &plan.parcels {
                if p.kind != ParcelKind::OwnBox {
                    assert!(p.weight_g <= 3000, "{p:?}");
                }
            }
            assert_eq!(units(&plan, stock("dining box").sku_id), 12);
        }
        let heavy = vec![stock("bottle"); 30];
        for plan in super::plans(&heavy, &box_l(), 2000) {
            assert!(plan.parcels.iter().all(|p| p.weight_g <= 2000), "{plan:?}");
        }
    }

    fn packing() -> impl Strategy<Value = Packing> {
        prop_oneof![
            Just(Packing::Satchel),
            Just(Packing::PreBoxed),
            Just(Packing::RequiresBox)
        ]
    }

    fn item() -> impl Strategy<Value = Item> {
        (0..6u128, packing(), 10..450i32, 10..450i32, 5..250i32, 0..3000i32).prop_map(|(n, packing, l, w, h, g)| Item {
            sku_id: Uuid::from_u128(n * 1_000_000 + u128::try_from(l * 1000 + w).unwrap()),
            name: format!("item {n}"),
            packing,
            size: Some(Size::new(l, w, h)),
            weight_g: g,
        })
    }

    fn shop() -> impl Strategy<Value = Vec<Packaging>> {
        prop::collection::vec(
            (
                any::<bool>(),
                100..600i32,
                100..600i32,
                30..400i32,
                prop::option::of(500..8000i32),
            ),
            0..4,
        )
        .prop_map(|ps| {
            ps.into_iter()
                .enumerate()
                .map(|(n, (flyer, l, w, h, max))| {
                    let (kind, h) = if flyer {
                        (PackagingKind::Satchel, h.min(l.min(w) - 1))
                    } else {
                        (PackagingKind::Box, h)
                    };
                    packaging(n as u128 + 1, kind, &format!("p{n}"), Size::new(l, w, h), max)
                })
                .collect()
        })
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(48))]

        #[test]
        fn every_item_ships_once_and_nothing_is_overloaded(items in prop::collection::vec(item(), 1..7), shop in shop()) {
            let plans = plans(&items, &shop);
            prop_assert!(!plans.is_empty());
            let mut want: HashMap<Uuid, i32> = HashMap::new();
            for i in &items {
                *want.entry(i.sku_id).or_default() += 1;
            }
            for plan in &plans {
                let mut got: HashMap<Uuid, i32> = HashMap::new();
                for p in &plan.parcels {
                    for l in &p.contents {
                        *got.entry(l.sku_id).or_default() += l.quantity;
                    }
                    if let Some(id) = p.packaging_id {
                        let pk = shop.iter().find(|s| s.id == id).unwrap();
                        prop_assert!(pk.max_weight_g.is_none_or(|m| p.weight_g <= m));
                        if pk.kind == PackagingKind::Box {
                            prop_assert_eq!(p.size, longest_first(grow(pk.size, BOX_WALLS_MM)));
                        }
                    }
                    // Fragile things never go in a flyer.
                    if p.kind == ParcelKind::Satchel {
                        for l in &p.contents {
                            let item = items.iter().find(|i| i.sku_id == l.sku_id).unwrap();
                            prop_assert_ne!(item.packing, Packing::RequiresBox);
                        }
                    }
                }
                prop_assert_eq!(&got, &want);
            }
        }

        #[test]
        fn same_basket_same_plans(items in prop::collection::vec(item(), 1..6), shop in shop()) {
            prop_assert_eq!(plans(&items, &shop), plans(&items, &shop));
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(24))]

        #[test]
        fn big_baskets_ship_every_item_once(kinds in prop::collection::vec((item(), 8..15usize), 3..5), shop in shop()) {
            let items: Vec<Item> = kinds.into_iter().flat_map(|(i, n)| vec![i; n]).collect();
            let mut want: HashMap<Uuid, i32> = HashMap::new();
            for i in &items {
                *want.entry(i.sku_id).or_default() += 1;
            }
            for plan in plans(&items, &shop) {
                let mut got: HashMap<Uuid, i32> = HashMap::new();
                for p in &plan.parcels {
                    for l in &p.contents {
                        *got.entry(l.sku_id).or_default() += l.quantity;
                    }
                    if p.kind != ParcelKind::OwnBox {
                        prop_assert!(p.weight_g <= DEFAULT_MAX_PARCEL_G);
                    }
                }
                prop_assert_eq!(&got, &want);
            }
        }
    }
}
