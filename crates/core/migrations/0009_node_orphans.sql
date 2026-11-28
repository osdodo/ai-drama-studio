-- Deleting a canvas node used to leave its outputs behind; node ids get reused, so new nodes "inherited" old outputs. Clear those orphans.
DELETE FROM generations WHERE owner_kind = 'node'
  AND (owner_id NOT IN (SELECT id FROM nodes)
       OR created_at < (SELECT created_at FROM nodes WHERE nodes.id = generations.owner_id));
