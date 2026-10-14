-- How the shop ships with EasyParcel: where parcels leave from, the box a
-- basket is quoted in, and what shoppers pay on top of the courier's price.
-- Admin-managed, so it lives here rather than in config.

-- Always exactly one row.
CREATE TABLE shipping_settings (
    singleton          BOOLEAN PRIMARY KEY DEFAULT true CHECK (singleton),
    -- Ship-from address. Couriers price from origin_postcode/origin_subdivision;
    -- the rest goes on the label when booking. Empty until an admin sets it,
    -- and EasyParcel offers nothing at checkout until then.
    origin_name        TEXT NOT NULL DEFAULT '',
    origin_phone       TEXT NOT NULL DEFAULT '',
    origin_address_1   TEXT NOT NULL DEFAULT '',
    origin_address_2   TEXT NOT NULL DEFAULT '',
    origin_city        TEXT NOT NULL DEFAULT '',
    origin_postcode    TEXT NOT NULL DEFAULT '',
    -- ISO 3166-2, e.g. MY-13 (Sarawak).
    origin_subdivision TEXT NOT NULL DEFAULT '',
    origin_country     CHAR(2) NOT NULL DEFAULT 'MY',
    -- The box every basket is quoted in, until products have their own sizes.
    -- Couriers charge the higher of actual and volumetric weight.
    parcel_length_cm   INTEGER NOT NULL DEFAULT 20 CHECK (parcel_length_cm > 0),
    parcel_width_cm    INTEGER NOT NULL DEFAULT 15 CHECK (parcel_width_cm > 0),
    parcel_height_cm   INTEGER NOT NULL DEFAULT 10 CHECK (parcel_height_cm > 0),
    -- Whether the courier collects from the origin, or the shop drops parcels off.
    -- EasyParcel has separate services for each.
    service_method     TEXT NOT NULL DEFAULT 'dropoff' CHECK (service_method IN ('dropoff', 'pickup')),
    -- Show only this many options at checkout, cheapest first.
    max_options        INTEGER NOT NULL DEFAULT 3 CHECK (max_options BETWEEN 1 AND 20),
    -- EasyParcel courier ids (e.g. EP-CR0DF) to offer; empty offers every courier.
    couriers           TEXT[] NOT NULL DEFAULT '{}',
    -- Shoppers pay courier price × (1 + markup_bp / 10000) + markup_fixed,
    -- rounded up to a multiple of round_up_to (0 = no rounding).
    markup_bp          INTEGER NOT NULL DEFAULT 0 CHECK (markup_bp BETWEEN 0 AND 10000),
    markup_fixed_amount BIGINT NOT NULL DEFAULT 0 CHECK (markup_fixed_amount >= 0),
    round_up_to_amount BIGINT NOT NULL DEFAULT 0 CHECK (round_up_to_amount >= 0),
    markup_currency    CHAR(3) NOT NULL DEFAULT 'MYR',
    updated_at         TIMESTAMPTZ NOT NULL DEFAULT now()
);

INSERT INTO shipping_settings DEFAULT VALUES;
