-- Domain policies: reversed domain column for prefix indexing, plus
-- per-domain daily usage mirroring daily_usage_by_app.

ALTER TABLE policies ADD COLUMN domain_pattern_rev TEXT;

CREATE INDEX IF NOT EXISTS idx_policies_user_target_domain_rev
    ON policies(user_id, target_type, domain_pattern_rev);

CREATE TABLE IF NOT EXISTS daily_usage_by_domain (
    date          TEXT NOT NULL,
    user_id       INTEGER NOT NULL,
    domain        TEXT NOT NULL,
    closed_millis INTEGER NOT NULL DEFAULT 0 CHECK(closed_millis >= 0),
    open_millis   INTEGER NOT NULL DEFAULT 0 CHECK(open_millis >= 0),
    total_millis  INTEGER GENERATED ALWAYS AS (closed_millis + open_millis) VIRTUAL,
    PRIMARY KEY (date, user_id, domain)
);

CREATE INDEX IF NOT EXISTS idx_daily_usage_by_domain_date ON daily_usage_by_domain(date);
CREATE INDEX IF NOT EXISTS idx_daily_usage_by_domain_user_date ON daily_usage_by_domain(user_id, date);
