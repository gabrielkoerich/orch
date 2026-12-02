-- The leader's Raft term when it assigned the task to owner_node. A worker rejects an older term
ALTER TABLE tasks ADD COLUMN owner_term INTEGER;
