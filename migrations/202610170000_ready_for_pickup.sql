-- A pickup order the shop has ready: the customer has been told to come.
-- Between paid and fulfilled, for pickup orders only.
ALTER TABLE orders DROP CONSTRAINT orders_status_check;
ALTER TABLE orders ADD CONSTRAINT orders_status_check
    CHECK (status IN ('pending_payment', 'paid', 'ready_for_pickup', 'fulfilled', 'cancelled', 'expired'));
ALTER TABLE orders ADD COLUMN ready_at TIMESTAMPTZ;
