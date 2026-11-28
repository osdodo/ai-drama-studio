-- Two-person reference: the characters swapped into a segment, as a JSON array; NULL = every authorized character in the project.
ALTER TABLE segments ADD COLUMN cast_json TEXT;
