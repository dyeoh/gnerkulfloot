-- A shipment's tracking history, as the carrier reports it.

CREATE TABLE shipment_events (
    shipment_id UUID NOT NULL REFERENCES shipments (id) ON DELETE CASCADE,
    -- The carrier's status code, e.g. EasyParcel's 4 "Delivery In Transit".
    status_code INTEGER NOT NULL,
    status      TEXT NOT NULL,
    occurred_at TIMESTAMPTZ NOT NULL,
    location    TEXT,
    -- Asking the carrier again re-reports the same events; they're kept once.
    PRIMARY KEY (shipment_id, status_code, occurred_at)
);
