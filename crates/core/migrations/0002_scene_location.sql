-- A scene's location name. location_id is backfilled once the M2 art stage creates location assets.
ALTER TABLE scenes ADD COLUMN location TEXT;
