-- Each assignment is answered by its own reply: the helper's first reply after it that no earlier assignment of
-- the same helper took. A further message the bot sent while the helper still worked therefore waits for the
-- helper's next answer, and a separate answer to it is forwarded on its own. An assignment ends unanswered only
-- when its helper ended or never ran; `shared` tells it when the earlier answer came after it was sent, so that
-- answer may cover it too.
WITH RECURSIVE pending AS (
  SELECT f.task,f.instruction,f.bot,f.launch,h.name,j.state,j.launch_key
  FROM helper_followups f JOIN helpers h ON h.launch=f.launch JOIN journal j ON j.id=f.launch
  WHERE f.cancelled=0 AND f.outbox IS NULL AND j.core_id=?1
), chain(launch,key,task,reply,shared) AS (
  SELECT f.launch,j.launch_key,f.task,
         (SELECT min(r.id) FROM journal r WHERE r.reply_for=j.launch_key AND r.kind='reply'
            AND trim(r.text)!='' AND r.id>f.task),0
  FROM helper_followups f JOIN journal j ON j.id=f.launch
  WHERE f.cancelled=0 AND f.launch IN (SELECT launch FROM pending)
    AND NOT EXISTS (SELECT 1 FROM helper_followups e WHERE e.launch=f.launch AND e.cancelled=0 AND e.task<f.task)
  UNION ALL
  SELECT c.launch,c.key,n.task,
         CASE WHEN c.reply IS NOT NULL THEN (SELECT min(r.id) FROM journal r WHERE r.reply_for=c.key
            AND r.kind='reply' AND trim(r.text)!='' AND r.id>max(n.task,c.reply)) END,
         coalesce(c.reply>n.task,0)
  FROM chain c JOIN helper_followups n ON n.launch=c.launch AND n.cancelled=0
   AND n.task=(SELECT min(task) FROM helper_followups WHERE launch=c.launch AND cancelled=0 AND task>c.task)
) SELECT p.task,p.instruction,p.bot,p.name,substr(r.text,1,2000),r.id,r.detail,p.launch,c.shared
  FROM pending p JOIN chain c ON c.task=p.task LEFT JOIN journal r ON r.id=c.reply
  WHERE r.id IS NOT NULL OR p.state IN ('not_sent','start_not_observed')
    OR p.task IN (SELECT value FROM json_each(?2))
  ORDER BY p.task LIMIT 50;
