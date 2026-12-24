-- Whether people @mentioned in a comment on this workspace's boards also get
-- an email. Off until an owner or admin turns it on, which needs the
-- workspace to have more than one member.
ALTER TABLE workspaces ADD COLUMN mention_emails BOOLEAN NOT NULL DEFAULT false;
