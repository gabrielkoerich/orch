-- When the owner_node's lease on the task runs out. The owner renews it, and recovery reads it in place of tmux
ALTER TABLE tasks ADD COLUMN lease_until TEXT;
