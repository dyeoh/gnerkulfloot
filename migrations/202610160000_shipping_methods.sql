-- Which shipping methods checkout offers, switched on and off by admins.
-- Used to be shipping.adapters in the config file; flat rates stay on by
-- default, as they were.
ALTER TABLE shipping_settings
    ADD COLUMN methods TEXT[] NOT NULL DEFAULT '{flat_rate}'
        CHECK (methods <@ ARRAY['flat_rate', 'easyparcel', 'pickup']::TEXT[]);
