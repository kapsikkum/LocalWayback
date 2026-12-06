-- Phase 6.5: optional PAR2-style parity for critical blobs (§6.5).
--
-- A parity set splits one existing blob into `data_shards` equal chunks and
-- stores `parity_shards` Reed–Solomon parity chunks beside it. Every shard is
-- an ordinary content-addressed blob written through the storage router, so
-- parity introduces no second storage tier and no private container: a shard
-- can be read with `blob_verify`, replicated, evicted and audited like any
-- other blob.
--
-- Safety: a parity set never replaces or deletes the source blob. `blobs` and
-- `blob_replicas` remain the only source of health truth; a parity set's state
-- describes the shards, never the source. Parity is opt-in (`[parity] enabled`)
-- and no row exists until an operator or an acknowledged collection asks for it.

CREATE TABLE parity_sets (
    id             TEXT PRIMARY KEY,
    blob_hash      TEXT NOT NULL,
    -- Optional provenance: the collection that justified the parity cost.
    -- Losing the collection must not lose the parity set.
    collection_id  TEXT REFERENCES collections (id) ON DELETE SET NULL,
    data_shards    INTEGER NOT NULL CHECK (data_shards BETWEEN 1 AND 128),
    parity_shards  INTEGER NOT NULL CHECK (parity_shards BETWEEN 1 AND 64),
    shard_bytes    INTEGER NOT NULL CHECK (shard_bytes > 0),
    total_bytes    INTEGER NOT NULL CHECK (total_bytes >= 0),
    state          TEXT NOT NULL DEFAULT 'creating'
                   CHECK (state IN ('creating', 'ready', 'degraded',
                                    'repairing', 'failed')),
    created_at     INTEGER NOT NULL,
    updated_at     INTEGER NOT NULL
);

-- One set per blob: creating a second is a no-op that returns the first.
CREATE UNIQUE INDEX idx_parity_sets_blob ON parity_sets (blob_hash);
CREATE INDEX idx_parity_sets_state ON parity_sets (state, updated_at DESC);
CREATE INDEX idx_parity_sets_collection ON parity_sets (collection_id);

CREATE TABLE parity_shards (
    id          TEXT PRIMARY KEY,
    set_id      TEXT NOT NULL REFERENCES parity_sets (id) ON DELETE CASCADE,
    -- 0..data_shards-1 are data; data_shards.. are parity.
    shard_index INTEGER NOT NULL,
    is_parity   INTEGER NOT NULL DEFAULT 0,
    size        INTEGER NOT NULL CHECK (size >= 0),
    blob_hash   TEXT NOT NULL,
    created_at  INTEGER NOT NULL
);

-- Covers the "every shard of this set, in order" read and the set_id index.
CREATE UNIQUE INDEX idx_parity_shards_set ON parity_shards (set_id, shard_index);
-- Reverse lookup: which sets depend on this content-addressed shard.
CREATE INDEX idx_parity_shards_blob ON parity_shards (blob_hash);
