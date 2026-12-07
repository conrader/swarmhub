BEGIN IMMEDIATE;
-- Automatic choice defaults are disabled (`bots/card_defaults.rs`): allow 'disabled' in
-- bot_card_defaults.state so pre-existing waiting rows settle cleanly without firing.
-- SQLite cannot change a CHECK constraint in place; the stored definition only gains a state, which
-- every existing row still satisfies (as in migrations 105 and 112). A replay finds nothing to replace.
-- RESET reloads the schema, and creating and dropping a table bumps the schema cookie for other
-- open connections.
PRAGMA writable_schema=ON;
UPDATE sqlite_schema SET sql=replace(sql, '''gone'', ''refused'')', '''gone'', ''refused'', ''disabled'')')
 WHERE type='table' AND name='bot_card_defaults';
PRAGMA writable_schema=RESET;
CREATE TABLE IF NOT EXISTS migrate_121_schema_bump(x);
DROP TABLE migrate_121_schema_bump;
PRAGMA user_version = 121;
COMMIT;
