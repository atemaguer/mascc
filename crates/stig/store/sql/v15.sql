    -- v15: the coordinator across machines (spec/store.md §7.2). A workspace's owner includes its user: the user of
    -- the token that registered it over TCP (NULL: the coordinator's own user, as every workspace of an older version).
    -- And the highest event sequence number the coordinator has applied for it from its forwarding process (0: none).
    ALTER TABLE workspace ADD COLUMN user TEXT;
    ALTER TABLE workspace ADD COLUMN forward_seq INTEGER NOT NULL DEFAULT 0;
