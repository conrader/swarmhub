-- Shared by the hook and sweep. A captured reply follows its boundary row,
-- even when it was written after the next assignment. Salvage may have no
-- terminal coordinates, so check both recorded assignments and launch tasks.
WITH RECURSIVE replies AS NOT MATERIALIZED (
  SELECT r.id,r.reply_for,r.boundary,r.captured_ns FROM helper_replies r
  WHERE trim(r.text,?5)!=''
    AND (coalesce(r.detail,'') NOT IN (?3,?4) OR NOT EXISTS (
      SELECT 1 FROM helper_replies final JOIN journal launch ON launch.launch_key=r.reply_for
      WHERE final.reply_for=r.reply_for
        AND (final.boundary,final.captured_ns,final.id)>(r.boundary,r.captured_ns,r.id)
        AND trim(final.text,?5)!='' AND coalesce(final.detail,'') NOT IN (?3,?4)
        AND NOT EXISTS (SELECT 1 FROM helper_followups f WHERE f.launch=launch.id
          AND f.task>r.boundary AND f.task<=final.boundary)
        AND NOT EXISTS (SELECT 1 FROM journal t WHERE t.kind='task' AND t.core_id=launch.core_id
          AND t.address=launch.address AND t.created_ms=launch.created_ms
          AND t.id>r.boundary AND t.id<=final.boundary)
    ))
)
