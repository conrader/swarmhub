BEGIN IMMEDIATE;
ALTER TABLE bot_work_breaker ADD COLUMN recent_hops_json TEXT NOT NULL DEFAULT '[]';
CREATE TABLE bot_work_breaker_pairs (
    work_id INTEGER NOT NULL,
    first_bot TEXT NOT NULL,
    second_bot TEXT NOT NULL,
    forward INTEGER NOT NULL,
    reverse INTEGER NOT NULL,
    PRIMARY KEY (work_id, first_bot, second_bot)
) WITHOUT ROWID;

-- Seed existing open lineages and ledgers once, retaining blocks, artifacts and trip state.
CREATE TEMP TABLE breaker_migration_hops AS
SELECT m.work, m.sender, m.receiver, m.sent_ms
FROM bot_messages m JOIN bot_work w ON w.id=m.work
WHERE m.kind IN ('ask','handoff')
  AND (w.state='open' OR EXISTS (SELECT 1 FROM bot_work_breaker b WHERE b.work_id=m.work));

INSERT INTO bot_work_breaker_pairs(work_id,first_bot,second_bot,forward,reverse)
SELECT work, min(sender,receiver), max(sender,receiver),
       sum(sender<receiver), sum(sender>=receiver)
FROM breaker_migration_hops
GROUP BY work, min(sender,receiver), max(sender,receiver);

WITH ranked AS (
    SELECT work, sent_ms, row_number() OVER (PARTITION BY work ORDER BY sent_ms DESC) AS rank
    FROM breaker_migration_hops
), totals AS (
    SELECT work, count(*) AS hops, max(sent_ms) AS last_hop,
           json_group_array(sent_ms ORDER BY rank) FILTER (WHERE rank<=4) AS recent
    FROM ranked GROUP BY work
), bots AS (
    SELECT work, sender AS bot FROM breaker_migration_hops
    UNION
    SELECT work, receiver FROM breaker_migration_hops
), distinct_bots AS (
    SELECT work, json_group_array(bot ORDER BY bot) AS ids FROM bots GROUP BY work
), trips AS (
    SELECT work_id, json_group_object(json_array(first_bot,second_bot),min(forward,reverse)) AS counts
    FROM bot_work_breaker_pairs GROUP BY work_id
)
INSERT INTO bot_work_breaker(work_id, hop_count, distinct_bots_json, pair_trips_json, recent_hops_json, updated_ms)
SELECT work, hops, ids, counts, recent, last_hop
FROM totals JOIN distinct_bots USING(work) JOIN trips ON work_id=work
WHERE true
ON CONFLICT(work_id) DO UPDATE SET
    hop_count=excluded.hop_count, distinct_bots_json=excluded.distinct_bots_json,
    pair_trips_json=excluded.pair_trips_json, recent_hops_json=excluded.recent_hops_json;

DROP TABLE breaker_migration_hops;
PRAGMA user_version = 142;
COMMIT;
