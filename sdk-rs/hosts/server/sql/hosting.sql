-- Which exchange box may act for which user (DESIGN.md, "Box lease in Postgres").
-- Idempotent; apply as the database owner. The boxes log in as `exchange_box`, which can only
-- run the functions below. Its password is set by hand, never here.

CREATE SCHEMA IF NOT EXISTS hosting;

CREATE TABLE IF NOT EXISTS hosting.box_lease (
    box        text PRIMARY KEY CHECK (box ~ '^[A-Za-z0-9-]{1,32}$'),
    -- The process that holds the lease.
    boot_id    uuid        NOT NULL,
    -- Raised by each new process and by each takeover. Whoever holds an older one is fenced.
    epoch      bigint      NOT NULL CHECK (epoch > 0),
    expires_at timestamptz NOT NULL,
    -- Since when the lease has run without a gap. See `place_user`.
    held_since timestamptz NOT NULL
);

CREATE TABLE IF NOT EXISTS hosting.user_residency (
    user_id   text PRIMARY KEY CHECK (octet_length(user_id) BETWEEN 1 AND 512),
    box       text        NOT NULL REFERENCES hosting.box_lease (box),
    -- The lease epoch the user was placed under. Older than the box's own: the user is nowhere.
    box_epoch bigint      NOT NULL CHECK (box_epoch > 0),
    placed_at timestamptz NOT NULL
);

ALTER TABLE hosting.box_lease ENABLE ROW LEVEL SECURITY;
ALTER TABLE hosting.user_residency ENABLE ROW LEVEL SECURITY;

-- How long one renewal lasts. A box counts it on its own steady clock from before it sent.
CREATE OR REPLACE FUNCTION hosting.lease_window() RETURNS interval
LANGUAGE sql IMMUTABLE SET search_path = '' AS $$ SELECT interval '60 seconds' $$;

-- How long after the expiry, on this server's clock, another box may take over.
CREATE OR REPLACE FUNCTION hosting.takeover_margin() RETURNS interval
LANGUAGE sql IMMUTABLE SET search_path = '' AS $$ SELECT interval '10 seconds' $$;

-- A new process, or one that was fenced and holds no user any more, takes its box's lease.
-- It doesn't wait for the previous process: a box runs one container with a fixed name, and
-- the unit removes the old one before it starts the next.
CREATE OR REPLACE FUNCTION hosting.start_box(p_box text, p_boot_id uuid)
RETURNS TABLE (epoch bigint, window_ms bigint)
LANGUAGE sql VOLATILE SECURITY DEFINER SET search_path = '' AS $$
    INSERT INTO hosting.box_lease AS lease (box, boot_id, epoch, expires_at, held_since)
    VALUES (p_box, p_boot_id, 1, clock_timestamp() + hosting.lease_window(), clock_timestamp())
    ON CONFLICT (box) DO UPDATE
       SET boot_id = excluded.boot_id,
           epoch = lease.epoch + 1,
           expires_at = clock_timestamp() + hosting.lease_window(),
           held_since = clock_timestamp()
    RETURNING lease.epoch, (extract(epoch FROM hosting.lease_window()) * 1000)::bigint
$$;

-- Heartbeat and lease in one. No row: the box was fenced. A lease that ran out is renewed as
-- long as nobody raised its epoch, so an outage of this database loses no user.
CREATE OR REPLACE FUNCTION hosting.renew_box(p_box text, p_boot_id uuid, p_epoch bigint)
RETURNS TABLE (window_ms bigint)
LANGUAGE sql VOLATILE SECURITY DEFINER SET search_path = '' AS $$
    UPDATE hosting.box_lease AS lease
       SET held_since = CASE WHEN lease.expires_at < clock_timestamp()
                             THEN clock_timestamp() ELSE lease.held_since END,
           expires_at = clock_timestamp() + hosting.lease_window()
     WHERE lease.box = p_box AND lease.boot_id = p_boot_id AND lease.epoch = p_epoch
    RETURNING (extract(epoch FROM hosting.lease_window()) * 1000)::bigint
$$;

-- Places a user on the calling box, if nobody else may act for them.
--   here       the caller owns the user under p_epoch
--   elsewhere  `owner` holds them and its lease runs, or ended too recently
--   wait       the owner's lease ran out, but the caller has not held its own for a whole
--              window without a gap. After an outage of this database every lease has run out,
--              and the first box back must not take the users of one that is about to renew.
--   no-lease   the caller's own lease is not running
CREATE OR REPLACE FUNCTION hosting.place_user(p_box text, p_boot_id uuid, p_epoch bigint, p_user_id text)
RETURNS TABLE (result text, owner text)
LANGUAGE plpgsql VOLATILE SECURITY DEFINER SET search_path = '' AS $$
DECLARE
    own     hosting.box_lease;
    held    hosting.user_residency;
BEGIN
    SELECT * INTO own FROM hosting.box_lease AS lease
     WHERE lease.box = p_box AND lease.boot_id = p_boot_id AND lease.epoch = p_epoch
       FOR SHARE;
    IF NOT FOUND OR own.expires_at <= clock_timestamp() THEN
        RETURN QUERY SELECT 'no-lease', NULL::text;
        RETURN;
    END IF;

    INSERT INTO hosting.user_residency (user_id, box, box_epoch, placed_at)
    VALUES (p_user_id, p_box, p_epoch, clock_timestamp())
    ON CONFLICT (user_id) DO NOTHING;
    SELECT * INTO held FROM hosting.user_residency AS residency
     WHERE residency.user_id = p_user_id FOR UPDATE;

    IF held.box = p_box AND held.box_epoch = p_epoch THEN
        RETURN QUERY SELECT 'here', p_box;
        RETURN;
    END IF;

    IF held.box <> p_box AND EXISTS (
        SELECT 1 FROM hosting.box_lease AS lease
         WHERE lease.box = held.box AND lease.epoch = held.box_epoch
    ) THEN
        IF own.held_since > clock_timestamp() - hosting.lease_window() THEN
            RETURN QUERY
            SELECT CASE WHEN lease.expires_at + hosting.takeover_margin() < clock_timestamp()
                        THEN 'wait' ELSE 'elsewhere' END, lease.box
              FROM hosting.box_lease AS lease WHERE lease.box = held.box;
            RETURN;
        END IF;
        -- Fences the whole box, in the transaction that takes the user. A renewal that got
        -- here first makes this match nothing; one that comes later finds the raised epoch.
        UPDATE hosting.box_lease AS lease SET epoch = lease.epoch + 1
         WHERE lease.box = held.box AND lease.epoch = held.box_epoch
           AND lease.expires_at + hosting.takeover_margin() < clock_timestamp();
        IF NOT FOUND AND EXISTS (
            SELECT 1 FROM hosting.box_lease AS lease
             WHERE lease.box = held.box AND lease.epoch = held.box_epoch
        ) THEN
            RETURN QUERY SELECT 'elsewhere', held.box;
            RETURN;
        END IF;
    END IF;

    UPDATE hosting.user_residency AS residency
       SET box = p_box, box_epoch = p_epoch, placed_at = clock_timestamp()
     WHERE residency.user_id = p_user_id;
    RETURN QUERY SELECT 'here', p_box;
END
$$;

DO $role$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'exchange_box') THEN
        CREATE ROLE exchange_box;
    END IF;
END
$role$;
ALTER ROLE exchange_box LOGIN NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS;
ALTER ROLE exchange_box SET statement_timeout = '3s';
ALTER ROLE exchange_box SET idle_in_transaction_session_timeout = '3s';

REVOKE ALL ON SCHEMA hosting FROM PUBLIC;
REVOKE ALL ON ALL TABLES IN SCHEMA hosting FROM PUBLIC, exchange_box;
REVOKE ALL ON ALL FUNCTIONS IN SCHEMA hosting FROM PUBLIC, exchange_box;
GRANT USAGE ON SCHEMA hosting TO exchange_box;
GRANT EXECUTE ON FUNCTION
    hosting.start_box(text, uuid),
    hosting.renew_box(text, uuid, bigint),
    hosting.place_user(text, uuid, bigint, text)
TO exchange_box;
