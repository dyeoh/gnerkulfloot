-- How heavy one parcel may be, and how many parcels an order can need before
-- staff are asked to check them. Couriers refuse parcels past their limit,
-- and an order in many parcels is worth a look before it's booked.

ALTER TABLE shipping_settings
    ADD COLUMN max_parcel_weight_g INTEGER NOT NULL DEFAULT 30000
        CHECK (max_parcel_weight_g BETWEEN 1000 AND 70000),
    ADD COLUMN check_parcels_over  INTEGER NOT NULL DEFAULT 10
        CHECK (check_parcels_over BETWEEN 1 AND 100);
