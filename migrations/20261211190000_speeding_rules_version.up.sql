-- Bumped by every rule or override change, in the same transaction that
-- re-derives road limits and marks days stale. A scanner pass loads the rules
-- once; when it saves a day it reads this number under a share lock, and if
-- the rules moved on it redoes the day with the new ones instead of writing
-- results judged by the old.
ALTER TABLE speeding.scan_state ADD COLUMN rules_version BIGINT NOT NULL DEFAULT 0;
