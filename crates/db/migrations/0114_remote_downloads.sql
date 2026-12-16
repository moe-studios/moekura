ALTER TABLE remote_searches
    ADD COLUMN api_delay_ms integer NOT NULL DEFAULT 1000 CHECK (api_delay_ms BETWEEN 0 AND 60000),
    ADD COLUMN download_delay_ms integer NOT NULL DEFAULT 1000 CHECK (download_delay_ms BETWEEN 0 AND 60000),
    ADD COLUMN download_concurrency integer NOT NULL DEFAULT 1 CHECK (download_concurrency BETWEEN 1 AND 16);
