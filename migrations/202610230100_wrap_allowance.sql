-- Room for wrapping around things that need a box (bubble wrap, paper),
-- added to every side before packing, in millimetres. Without it, fragile
-- things are packed edge to edge and orders are priced in boxes too small.
ALTER TABLE shipping_settings
    ADD COLUMN wrap_allowance_mm INTEGER NOT NULL DEFAULT 10
        CHECK (wrap_allowance_mm BETWEEN 0 AND 100);
