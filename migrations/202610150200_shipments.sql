-- Parcels booked with a carrier for an order: what was booked, what it cost,
-- the label, and where it is.

CREATE TABLE shipments (
    id                   UUID PRIMARY KEY,
    order_id             UUID NOT NULL REFERENCES orders (id) ON DELETE CASCADE,
    adapter              TEXT NOT NULL,
    -- The carrier's service, e.g. EasyParcel's EP-CS050 ("J&T Express (Drop-Off)").
    service_id           TEXT NOT NULL,
    service_name         TEXT NOT NULL DEFAULT '',
    courier_name         TEXT NOT NULL DEFAULT '',
    -- booking: asked the carrier, answer not recorded yet (it may have gone
    -- through). booked: confirmed. failed: the carrier refused. cancelled: undone.
    status               TEXT NOT NULL CHECK (status IN ('booking', 'booked', 'failed', 'cancelled')),
    -- The carrier's reason, when it refused.
    failure              TEXT,
    -- From the booking request, so a retried request finds this shipment.
    idempotency_key      TEXT,
    -- The carrier's own numbers.
    carrier_order_number TEXT,
    shipment_number      TEXT UNIQUE,
    awb_number           TEXT,
    -- The printable label.
    awb_url              TEXT,
    tracking_url         TEXT,
    -- What the carrier charged the shop.
    cost_amount          BIGINT,
    cost_currency        CHAR(3),
    collection_date      DATE NOT NULL,
    -- The carrier's latest tracking status, e.g. 4 "Delivery In Transit".
    tracking_status_code INTEGER,
    tracking_status      TEXT,
    delivered_at         TIMESTAMPTZ,
    -- When to next ask the carrier how it's going; NULL once it can't change.
    next_check_at        TIMESTAMPTZ,
    booked_by            UUID REFERENCES users (id) ON DELETE SET NULL,
    booked_at            TIMESTAMPTZ,
    created_at           TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at           TIMESTAMPTZ NOT NULL DEFAULT now(),
    CHECK ((cost_amount IS NULL) = (cost_currency IS NULL))
);

-- One live shipment per order: a second booking (a double click, two staff at
-- once) is refused by the database, before anyone is charged twice.
CREATE UNIQUE INDEX shipments_one_live_per_order ON shipments (order_id)
    WHERE status IN ('booking', 'booked');
CREATE INDEX shipments_order_id_idx ON shipments (order_id);
CREATE INDEX shipments_next_check_idx ON shipments (next_check_at) WHERE next_check_at IS NOT NULL;
