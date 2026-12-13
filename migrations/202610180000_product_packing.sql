-- How each product travels and how big each variant is, so checkout can work
-- out which parcels an order needs.

-- satchel: fine in a plastic flyer. pre_boxed: its own box can be labelled and
-- sent as it is. requires_box: fragile or loose, so it goes in one of the
-- shop's boxes.
ALTER TABLE products ADD COLUMN packing TEXT NOT NULL DEFAULT 'satchel'
    CHECK (packing IN ('satchel', 'pre_boxed', 'requires_box'));

-- A variant's size as sold (in its own box, if it has one), in millimetres.
-- All three or none: NULL until someone measures it.
ALTER TABLE skus
    ADD COLUMN length_mm INTEGER CHECK (length_mm > 0),
    ADD COLUMN width_mm  INTEGER CHECK (width_mm > 0),
    ADD COLUMN height_mm INTEGER CHECK (height_mm > 0),
    ADD CONSTRAINT skus_size_complete CHECK (
        (length_mm IS NULL) = (width_mm IS NULL) AND (width_mm IS NULL) = (height_mm IS NULL)
    );
