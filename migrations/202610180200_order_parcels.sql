-- The parcels an order goes in, as chosen at checkout: what each is packed
-- in, its size and weight as a courier measures them, and what's inside.
-- Each parcel is booked with a carrier on its own, so shipments now belong to
-- a parcel, and the one box size in the shipping settings goes.

CREATE TABLE order_parcels (
    id           UUID PRIMARY KEY,
    order_id     UUID NOT NULL REFERENCES orders (id) ON DELETE CASCADE,
    position     INTEGER NOT NULL,
    -- satchel: one of the shop's flyers. box: one of its boxes. own_box:
    -- something sent in its own box, with the label on it.
    kind         TEXT NOT NULL CHECK (kind IN ('satchel', 'box', 'own_box')),
    -- The flyer or box, while it's still on the list.
    packaging_id UUID REFERENCES packagings (id) ON DELETE SET NULL,
    -- e.g. "Flyer L (A3)", or the item's name when it's sent in its own box.
    name         TEXT NOT NULL,
    -- Outside, in millimetres, longest first.
    length_mm    INTEGER NOT NULL CHECK (length_mm > 0),
    width_mm     INTEGER NOT NULL CHECK (width_mm > 0),
    height_mm    INTEGER NOT NULL CHECK (height_mm > 0),
    -- Contents and packaging.
    weight_g     INTEGER NOT NULL CHECK (weight_g >= 0),
    -- [{"sku_id": "…", "quantity": 2}, …]
    contents     JSONB NOT NULL DEFAULT '[]',
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (order_id, position)
);

-- Orders placed before this were quoted as one parcel in the settings' box.
INSERT INTO order_parcels (id, order_id, position, kind, name, length_mm, width_mm, height_mm, weight_g, contents)
SELECT gen_random_uuid(), o.id, 0, 'box', 'Parcel',
       s.parcel_length_cm * 10, s.parcel_width_cm * 10, s.parcel_height_cm * 10,
       COALESCE((SELECT SUM(k.weight_g * l.quantity) FROM order_lines l JOIN skus k ON k.id = l.sku_id
                 WHERE l.order_id = o.id), 0),
       COALESCE((SELECT jsonb_agg(jsonb_build_object('sku_id', l.sku_id, 'quantity', l.quantity) ORDER BY l.position)
                 FROM order_lines l WHERE l.order_id = o.id), '[]')
FROM orders o CROSS JOIN shipping_settings s
WHERE o.shipping_option ->> 'adapter' IS DISTINCT FROM 'pickup';

ALTER TABLE shipments ADD COLUMN parcel_id UUID REFERENCES order_parcels (id) ON DELETE CASCADE;
UPDATE shipments sh SET parcel_id = p.id FROM order_parcels p WHERE p.order_id = sh.order_id;
ALTER TABLE shipments ALTER COLUMN parcel_id SET NOT NULL;

-- One live shipment per parcel: a second booking (a double click, two staff
-- at once) is refused by the database, before anyone is charged twice.
DROP INDEX shipments_one_live_per_order;
CREATE UNIQUE INDEX shipments_one_live_per_parcel ON shipments (parcel_id)
    WHERE status IN ('booking', 'booked');

ALTER TABLE shipping_settings
    DROP COLUMN parcel_length_cm,
    DROP COLUMN parcel_width_cm,
    DROP COLUMN parcel_height_cm;
