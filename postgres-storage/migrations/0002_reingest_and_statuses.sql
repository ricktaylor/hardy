-- no-transaction
-- sqlx sends this file as one simple query, which PostgreSQL runs as one
-- implicit transaction, ended early by the COMMIT below. An enum value added
-- by ALTER TYPE cannot be used until the addition commits, and the indexes
-- further down name the new values, so the additions commit first. IF NOT
-- EXISTS lets a run that stopped after that COMMIT apply again cleanly.

-- Transfers a CLA accepted and will report on later; bundles queued for
-- dispatch; and local delivery, mirroring forwarding: queued for a service,
-- then claimed before on_deliver.
ALTER TYPE bundle_status ADD VALUE IF NOT EXISTS 'forward_ack_pending';
ALTER TYPE bundle_status ADD VALUE IF NOT EXISTS 'dispatch_pending';
ALTER TYPE bundle_status ADD VALUE IF NOT EXISTS 'deliver_pending';
ALTER TYPE bundle_status ADD VALUE IF NOT EXISTS 'delivery_ack_pending';
COMMIT;

-- Records written by v0.2.0 predate the current record format, and cannot
-- be rewritten here: the ingress CLA name was never stored, and the
-- extension fields, scheduled removals and classification all come from
-- the bundle's bytes, the node's keys and its classifiers. So every live
-- record goes, with its identity row, so that the recovery that follows an
-- upgrade re-ingests each bundle's data as an orphan instead of refusing it
-- as a duplicate. An identity row with no metadata is a tombstone, and
-- stays to refuse a replay. Marks go with their metadata rows.
CREATE TEMPORARY TABLE upgraded_records ON COMMIT DROP AS SELECT id FROM metadata;
DELETE FROM metadata;
DELETE FROM bundles WHERE id IN (SELECT id FROM upgraded_records);

-- reset_peer_ack_pending's sweep is one UPDATE by peer.
CREATE INDEX IF NOT EXISTS idx_metadata_forward_ack_pending
    ON metadata (peer_id)
    WHERE status = 'forward_ack_pending';

-- The per-service delivery channel's poller pages by (received_at, id)
-- within one service_eid, and reset_service_queue sweeps by service_eid.
-- Nothing polls or sweeps 'delivery_ack_pending'.
CREATE INDEX IF NOT EXISTS idx_metadata_deliver_pending
    ON metadata (service_eid, received_at, id)
    WHERE status = 'deliver_pending';

-- The dispatch queue's poller pages by (received_at, id). Nothing polls
-- 'dispatching' any more, so its index only costs maintenance.
CREATE INDEX IF NOT EXISTS idx_metadata_dispatch_pending
    ON metadata (received_at ASC, id ASC)
    WHERE status = 'dispatch_pending';
DROP INDEX IF EXISTS idx_metadata_dispatching;

-- A ForwardPending assignment carries its resolved adjacency, so the egress
-- channels' recovery re-delivers the routing decision intact. Only
-- ForwardPending rows populate it.
ALTER TABLE metadata ADD COLUMN IF NOT EXISTS next_hop TEXT;
