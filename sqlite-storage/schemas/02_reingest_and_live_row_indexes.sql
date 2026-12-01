-- Records written by v0.2.0 predate the current record format, and cannot
-- be rewritten here: the ingress CLA name was never stored, and the
-- extension fields, scheduled removals and classification all come from
-- the bundle's bytes, the node's keys and its classifiers. So every live
-- record goes, with its recovery mark and its waiting-queue entry, and the
-- recovery that follows an upgrade re-ingests each bundle's data as an
-- orphan. Tombstones stay, so their bundle ids still refuse a replay. The
-- children go first, so the deletes trip no foreign key whatever the
-- connection's foreign_keys setting.
DELETE FROM unconfirmed_bundles;
DELETE FROM waiting_queue;
DELETE FROM bundles WHERE bundle IS NOT NULL;

-- Keep tombstones out of the secondary indexes. A tombstone is a row whose
-- bundle and status columns are NULL: no query selects it by expiry or by
-- status, and left in the indexes, each one would cost two entries for as
-- long as its row lives, and the expiry poll would walk every tombstone
-- that sorts ahead of the first live bundle. Both predicates are ones the
-- planner proves from the queries themselves: every status-keyed query
-- compares status_code with =, which a NULL never satisfies, and the expiry
-- poll and the recovery scan carry the term `bundle IS NOT NULL` word for
-- word.
DROP INDEX idx_bundles_expiry;
CREATE INDEX idx_bundles_expiry ON bundles(expiry ASC) WHERE bundle IS NOT NULL;

-- Serve the queue polls' page query in index order: without this index
-- every drain page sorts the whole matching backlog, O(B^2) row visits to
-- drain B bundles, in exactly the overload the storage poller exists for.
-- received_at precedes status_param3 so that the sort is in-index straight
-- after the (status_code, status_param1, status_param2) equality prefix,
-- and the order stays right for a poll that leaves status_param3 open. It
-- has the two status indexes as strict leading prefixes, so they go. The
-- received_at index goes too: every other query ordered by received_at
-- either has a status prefix this index serves, or, like poll_waiting's
-- page read, sorts one page of rows it fetched by id.
DROP INDEX idx_bundles_status;
DROP INDEX idx_bundles_status_peer;
DROP INDEX idx_bundles_received_at;
CREATE INDEX idx_bundles_status_received ON bundles(status_code, status_param1, status_param2, received_at ASC, status_param3) WHERE status_code IS NOT NULL;
