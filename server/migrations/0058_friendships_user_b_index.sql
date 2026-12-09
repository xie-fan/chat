-- Index on friendships(user_b, user_a) so lookups filtering by user_b = $1
-- can use index / index-only scans instead of sequential scans.
CREATE INDEX IF NOT EXISTS idx_friendships_user_b ON friendships(user_b, user_a);
