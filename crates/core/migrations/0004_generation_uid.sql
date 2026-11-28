-- A stable id for outputs: input hashes reference it instead of the autoincrement id, so a project exported to another machine, with ids reassigned, does not all go stale.
ALTER TABLE generations ADD COLUMN uid TEXT;
UPDATE generations SET uid = lower(hex(randomblob(8))) WHERE uid IS NULL;
CREATE UNIQUE INDEX generations_uid ON generations(uid);
