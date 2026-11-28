-- How an approved image is run (marketplace software): as which user, and where its data
-- volume is mounted. An image that starts as root only to hand over to its own user is run as
-- that user from the start (no capabilities are given), with the volume on its own data folder,
-- which a new volume takes over from the image together with its owner.
ALTER TABLE container_images
    -- `uid:gid`, never root; empty: the image's own user.
    ADD COLUMN run_as text NOT NULL DEFAULT ''
        CONSTRAINT container_images_run_as_format
            CHECK (run_as = '' OR run_as ~ '^[1-9][0-9]{0,9}:[0-9]{1,10}$'),
    ADD COLUMN data_path text NOT NULL DEFAULT '/data'
        CONSTRAINT container_images_data_path_format
            CHECK (data_path ~ '^(/[A-Za-z0-9_][A-Za-z0-9._-]{0,63}){1,8}$' AND length(data_path) <= 200);
