-- Limits that stop one shopper holding a product's stock with orders they
-- never pay for.

-- The most of a variant one order may take; no limit when NULL.
ALTER TABLE skus ADD COLUMN max_per_order INTEGER CHECK (max_per_order > 0);

-- Who placed an order, as a SHA-256 of their address's rate-limit bucket
-- (never the address itself), so one client can only hold a few unpaid
-- orders at once. NULL for orders staff place, and orders before this.
ALTER TABLE orders ADD COLUMN client_hash BYTEA;
CREATE INDEX orders_unpaid_by_client_idx ON orders (client_hash) WHERE status = 'pending_payment';
