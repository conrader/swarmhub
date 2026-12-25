-- A normal direct turn's first reply reaches the app through its live turn.
-- A second reply to the same task can arrive much later, even with the app closed.
-- A person steer (detail='steer') into a background/bot_outbox turn has no live direct turn
-- of its own, so its first and subsequent replies must never be dropped.
SELECT r.id,r.reply_for
FROM journal r
JOIN journal launch ON launch.launch_key=r.reply_for
LEFT JOIN journal_reply_boundaries b ON b.reply_id=r.id
LEFT JOIN journal_reply_captures c ON c.reply_id=r.id
JOIN journal task ON task.id=(
    SELECT t.id FROM journal t
    WHERE t.id IN (SELECT launch.id UNION ALL SELECT id FROM journal
                   WHERE core_id=launch.core_id AND address=launch.address AND created_ms=launch.created_ms AND id<=coalesce(b.after_id,r.id))
      AND t.kind='task' AND t.state!='not_sent' AND t.text!=''
      AND t.detail IS NOT 'fast_desk_direct' AND t.detail IS NOT 'fast_desk_action'
      AND t.in_reply_to IS NULL AND t.thread_reply_token IS NULL AND t.id<=coalesce(b.after_id,r.id)
    ORDER BY t.id DESC LIMIT 1
)
-- A replay can establish an earlier answer after the cursor passed its follow-up.
-- Revisit only replies from that launch between capture and the previous cursor.
WHERE r.id IN (
    SELECT id FROM journal WHERE id>?1 AND id<=?2 AND kind='reply'
    UNION
    -- CROSS JOIN keeps this order. Left to itself SQLite starts from every reply ever stored.
    SELECT prior.id FROM journal_reply_boundaries late
    CROSS JOIN journal answer ON answer.id=late.reply_id
    CROSS JOIN journal prior ON prior.reply_for=answer.reply_for AND prior.kind='reply'
        AND prior.id>late.after_id AND prior.id<=?1
    WHERE late.reply_id>?1 AND late.reply_id<=?2
)
  AND r.kind='reply' AND r.detail IS NOT 'fast_desk' AND r.answers_task IS NULL AND trim(r.text)!=''
  AND task.id>coalesce((SELECT CAST(value AS INTEGER) FROM bot_state WHERE key='floor:'||r.reply_for),0)
  AND (
    EXISTS (SELECT 1 FROM journal p LEFT JOIN journal_reply_boundaries pb ON pb.reply_id=p.id
            LEFT JOIN journal_reply_captures pc ON pc.reply_id=p.id
            WHERE p.reply_for=r.reply_for AND p.kind='reply'
              AND p.detail IS NOT 'fast_desk' AND p.answers_task IS NULL AND p.id>task.id
              AND coalesce(pb.after_id,p.id)>=task.id
              AND (coalesce(pb.after_id,p.id),coalesce(pc.captured_ns,0),p.id)
                <(coalesce(b.after_id,r.id),coalesce(c.captured_ns,0),r.id))
    OR (
      task.detail='steer'
      AND EXISTS (
        SELECT 1 FROM bot_outbox o
        WHERE o.task=(
          SELECT a.id FROM journal a
          WHERE a.id IN (SELECT launch.id UNION ALL SELECT id FROM journal
                         WHERE core_id=launch.core_id AND address=launch.address AND created_ms=launch.created_ms AND id<task.id)
            AND a.kind='task' AND a.state!='not_sent' AND a.text!=''
            AND a.in_reply_to IS NULL AND a.thread_reply_token IS NULL
            AND coalesce(a.detail,'')!='steer' AND a.id<task.id
          ORDER BY a.id DESC LIMIT 1
        )
      )
    )
  )
  AND NOT EXISTS (SELECT 1 FROM group_members WHERE launch_key=r.reply_for)
  AND NOT EXISTS (SELECT 1 FROM bot_outbox o WHERE o.task=task.id)
  AND NOT EXISTS (SELECT 1 FROM bot_history h WHERE h.journal=r.id)
ORDER BY r.id;
