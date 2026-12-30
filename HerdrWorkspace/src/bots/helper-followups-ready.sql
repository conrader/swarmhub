-- Each assignment is answered by its own reply: the helper's first reply after it that no earlier assignment of
-- the same helper took. A further message the bot sent while the helper still worked therefore waits for the
-- helper's next answer, and a separate answer to it is forwarded on its own. An assignment ends unanswered only
-- when its helper ended or never ran; `shared` tells it when the earlier answer came after it was sent, so that
-- answer may cover it too.
, pending AS (
  -- With a terminal, the launch state describes only the first delivery. A resend
  -- leaves that receipt unchanged. Only the Core snapshot can establish closure.
  SELECT f.task,f.instruction,f.bot,f.launch,h.name,
         j.address IS NULL AND j.state IN ('not_sent','start_not_observed') AS never_ran
  FROM helper_followups f JOIN helpers h ON h.launch=f.launch JOIN journal j ON j.id=f.launch
  WHERE f.cancelled=0 AND f.outbox IS NULL AND j.core_id=?1
), assignments AS (
  -- Handing a reply to automatic review suppresses its direct wake (cancelled=1), but it still
  -- consumed that reply. Keep it in the ordering even after the review completes or is skipped.
  SELECT f.launch,f.task,row_number() OVER (PARTITION BY f.launch ORDER BY f.task) AS ordinal
  FROM helper_followups f
  WHERE f.launch IN (SELECT launch FROM pending)
    AND (f.cancelled=0 OR EXISTS (SELECT 1 FROM helper_review_chains h
                                 WHERE h.source_launch=f.launch AND h.source_task=f.task))
), chain(launch,key,task,ordinal,reply,shared) AS (
  SELECT f.launch,j.launch_key,f.task,f.ordinal,
         (SELECT r.id FROM replies r WHERE r.reply_for=j.launch_key
            AND r.boundary>=f.task
          ORDER BY r.boundary,r.captured_ns,r.id LIMIT 1),0
  FROM assignments f JOIN journal j ON j.id=f.launch
  WHERE f.ordinal=1
  UNION ALL
  SELECT c.launch,c.key,n.task,n.ordinal,
         CASE WHEN c.reply IS NOT NULL THEN (SELECT r.id FROM replies r WHERE r.reply_for=c.key
            AND r.boundary>=n.task
            AND (r.boundary,r.captured_ns,r.id)>(coalesce(prev_b.after_id,c.reply),coalesce(prev_c.captured_ns,0),c.reply)
          ORDER BY r.boundary,r.captured_ns,r.id LIMIT 1) END,
         coalesce(coalesce(prev_b.after_id,c.reply)>=n.task,0)
  FROM chain c JOIN assignments n ON n.launch=c.launch AND n.ordinal=c.ordinal+1
  -- The place of the earlier reply, as `helper_replies` gives it. Joining that view here would make SQLite read every
  -- reply of the journal first.
  LEFT JOIN journal_reply_boundaries prev_b ON prev_b.reply_id=c.reply
  LEFT JOIN journal_reply_captures prev_c ON prev_c.reply_id=c.reply
) SELECT p.task,p.instruction,p.bot,p.name,substr(r.text,1,2000),r.id,r.detail,p.launch,c.shared
  FROM pending p JOIN chain c ON c.task=p.task LEFT JOIN journal r ON r.id=c.reply
  WHERE r.id IS NOT NULL OR p.never_ran
    OR p.task IN (SELECT value FROM json_each(?2))
  ORDER BY p.task LIMIT 50;
