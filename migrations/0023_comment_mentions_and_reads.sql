-- People @mentioned in a comment. The body keeps the plain "@Name" text;
-- this table says which user each mention points at.
CREATE TABLE comment_mentions (
    comment_id TEXT NOT NULL REFERENCES board_comments(id) ON DELETE CASCADE,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    PRIMARY KEY (comment_id, user_id)
);
CREATE INDEX comment_mentions_user_idx ON comment_mentions(user_id);

-- When each person last opened a thread (its root comment), so the editor can
-- mark threads with newer comments from others as unread.
CREATE TABLE comment_thread_reads (
    thread_id TEXT NOT NULL REFERENCES board_comments(id) ON DELETE CASCADE,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    read_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (thread_id, user_id)
);
CREATE INDEX comment_thread_reads_user_idx ON comment_thread_reads(user_id);
