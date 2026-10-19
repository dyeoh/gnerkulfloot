-- The flyers and boxes the shop packs orders in. Couriers price a parcel by
-- the greater of its weight and its size, so which one an order goes in
-- changes what it costs.

CREATE TABLE packagings (
    id           UUID PRIMARY KEY,
    -- satchel: a plastic flyer. box: a carton.
    kind         TEXT NOT NULL CHECK (kind IN ('satchel', 'box')),
    name         TEXT NOT NULL,
    -- In millimetres. A box's inside size; a satchel's flat size, with
    -- height_mm how thick it can be filled.
    length_mm    INTEGER NOT NULL CHECK (length_mm > 0),
    width_mm     INTEGER NOT NULL CHECK (width_mm > 0),
    height_mm    INTEGER NOT NULL CHECK (height_mm > 0),
    -- What it can hold, in grams; no limit when NULL.
    max_weight_g INTEGER CHECK (max_weight_g > 0),
    -- Its own weight, added to the parcel's.
    weight_g     INTEGER NOT NULL DEFAULT 0 CHECK (weight_g >= 0),
    active       BOOLEAN NOT NULL DEFAULT true,
    position     INTEGER NOT NULL DEFAULT 0,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- EasyParcel's L (A3) and XL (A2) flyers, as a start. Measure the ones you
-- buy and correct them.
INSERT INTO packagings (id, kind, name, length_mm, width_mm, height_mm, weight_g, position) VALUES
    (gen_random_uuid(), 'satchel', 'Flyer L (A3)', 395, 295, 100, 20, 0),
    (gen_random_uuid(), 'satchel', 'Flyer XL (A2)', 498, 390, 150, 30, 1);
