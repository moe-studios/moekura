CREATE TABLE remote_searches (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    site text NOT NULL,
    kind text NOT NULL,
    query text NOT NULL,
    login text NOT NULL DEFAULT '',
    api_key text NOT NULL DEFAULT '',
    uploader_id bigint REFERENCES users (id) ON DELETE SET NULL,
    include_notes boolean NOT NULL DEFAULT false,
    include_pools boolean NOT NULL DEFAULT false,
    -- A NULL interval makes this a one-time import.
    interval_minutes integer CHECK (interval_minutes BETWEEN 1 AND 10080),
    cursor text NOT NULL,
    enabled boolean NOT NULL DEFAULT true,
    finished boolean NOT NULL DEFAULT false,
    generation bigint NOT NULL DEFAULT 0,
    imported bigint NOT NULL DEFAULT 0,
    duplicates bigint NOT NULL DEFAULT 0,
    failed bigint NOT NULL DEFAULT 0,
    last_checked_at timestamptz,
    next_check_at timestamptz DEFAULT now(),
    last_error text
);
