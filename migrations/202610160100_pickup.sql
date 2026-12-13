-- Picking up from the shop: where, and when it's open. Shown to shoppers at
-- checkout and on their order; empty until an admin sets it, and the pickup
-- method can't be switched on until then.
ALTER TABLE shipping_settings
    ADD COLUMN pickup_name      TEXT NOT NULL DEFAULT '',
    ADD COLUMN pickup_address_1 TEXT NOT NULL DEFAULT '',
    ADD COLUMN pickup_address_2 TEXT NOT NULL DEFAULT '',
    ADD COLUMN pickup_city      TEXT NOT NULL DEFAULT '',
    -- A state name as shoppers write it (e.g. Sarawak), so tax rules match it.
    ADD COLUMN pickup_state     TEXT NOT NULL DEFAULT '',
    ADD COLUMN pickup_postcode  TEXT NOT NULL DEFAULT '',
    ADD COLUMN pickup_country   CHAR(2) NOT NULL DEFAULT 'MY',
    -- Free text, e.g. "Mon–Sat 10am–6pm".
    ADD COLUMN pickup_hours     TEXT NOT NULL DEFAULT '';
