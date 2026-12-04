BEGIN IMMEDIATE;
-- Google retired Gemini CLI for free, AI Pro and AI Ultra accounts (June 2026) in favour of Antigravity CLI, which
-- runs the same Gemini models. A bot that ran Gemini CLI moves to Antigravity: its name, chat (the journal under its
-- agent name), notes, goals and avatar stay; its model becomes Antigravity's default, because Gemini CLI's model
-- names ("auto", "pro", "gemini-2.5-pro") are not Antigravity's. Its Gemini CLI session cannot carry over: its first
-- Antigravity agent reads the chat so far instead (`program_carry:<bot>`), and while this server has no Antigravity
-- CLI its chat says so once (`gemini_retired:<bot>`, `bots::retired`). The revision trigger counts the move, so the
-- app takes it as a change made on the server. A replay changes nothing.
INSERT OR IGNORE INTO bot_state(key,value)
  SELECT 'gemini_retired:'||id,'pending' FROM bots
  WHERE removed_ms IS NULL AND lower(trim(template)) IN ('swarmhub-gemini','gemini');
INSERT OR IGNORE INTO bot_state(key,value)
  SELECT 'program_carry:'||id,'1' FROM bots
  WHERE removed_ms IS NULL AND lower(trim(template)) IN ('swarmhub-gemini','gemini');
UPDATE bots SET template='swarmhub-antigravity',model=''
  WHERE lower(trim(template)) IN ('swarmhub-gemini','gemini');
-- The fleet's quota fallback list and default models name Gemini CLI no more.
UPDATE bot_state SET value=json_set(value,'$.fallback_models',
    (SELECT json_group_array(json(e.value)) FROM json_each(bot_state.value,'$.fallback_models') e
     WHERE lower(coalesce(json_extract(e.value,'$.template'),'')) NOT IN ('swarmhub-gemini','gemini')))
  WHERE key='settings' AND json_valid(value) AND json_type(value,'$.fallback_models')='array';
UPDATE bot_state SET value=json_remove(value,'$.default_models.gemini')
  WHERE key='settings' AND json_valid(value) AND json_type(value,'$.default_models.gemini') IS NOT NULL;
PRAGMA user_version = 110;
COMMIT;
