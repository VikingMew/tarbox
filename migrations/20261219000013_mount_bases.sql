-- A COW overlay follows a live lower source. Pin its lower bytes separately
-- at snapshot time so future source writes cannot change a checkpoint.
CREATE TABLE mount_lower (
 layer_id uuid NOT NULL REFERENCES layers ON DELETE CASCADE,
 path text NOT NULL, kind varchar(8) NOT NULL, mode integer NOT NULL,
 uid integer NOT NULL,gid integer NOT NULL,modified timestamptz NOT NULL,
 content bytea NOT NULL,
 PRIMARY KEY(layer_id,path)
);
CREATE TABLE mount_lower_refs (
 layer_id uuid PRIMARY KEY REFERENCES layers ON DELETE CASCADE,
 base_id uuid NOT NULL REFERENCES layers ON DELETE CASCADE
);
