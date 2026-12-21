-- The external monitor reports the independently measured UTC of each
-- approved upstream at the same instant, including unsynchronised samples.
CREATE TABLE record_clock_policy (
    tenant_id uuid PRIMARY KEY REFERENCES record_policy,
    sources text[] NOT NULL CHECK(cardinality(sources)>=2 AND array_position(sources,NULL) IS NULL),
    max_skew_ms integer NOT NULL CHECK(max_skew_ms>0),
    max_age_seconds integer NOT NULL CHECK(max_age_seconds>0)
);
CREATE TABLE record_clock_samples (
    tenant_id uuid NOT NULL REFERENCES record_clock_policy,
    sample bigint GENERATED ALWAYS AS IDENTITY,
    received_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    readings jsonb NOT NULL CHECK(jsonb_typeof(readings)='object'),
    synchronized boolean NOT NULL,
    healthy boolean NOT NULL,
    incident bigint NOT NULL,
    monitor name NOT NULL DEFAULT session_user,
    PRIMARY KEY(tenant_id,sample)
);
-- A regressed clock cannot safely append a dated event to the main chain.
-- Preserve these denials separately and require a later reviewed sample.
CREATE TABLE record_clock_faults (
    tenant_id uuid NOT NULL REFERENCES record_policy,
    attempt_id uuid NOT NULL,
    request_id uuid NOT NULL,
    operation text NOT NULL,
    actor jsonb NOT NULL,
    observed_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    last_sample bigint NOT NULL,
    PRIMARY KEY(tenant_id,attempt_id)
);
CREATE INDEX clock_fault_watermark ON record_clock_faults(tenant_id,last_sample);
CREATE TABLE record_clock_reviews (
    tenant_id uuid NOT NULL,
    sample bigint NOT NULL,
    reason text NOT NULL CHECK(btrim(reason)<>''),
    reviewer name NOT NULL DEFAULT session_user,
    reviewed_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY(tenant_id,sample),
    FOREIGN KEY(tenant_id,sample) REFERENCES record_clock_samples
);

CREATE FUNCTION evaluate_record_clock() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    policy record_clock_policy;
    prior record_clock_samples;
    earliest timestamptz;
    latest timestamptz;
    tolerance interval;
    n integer;
BEGIN
    SELECT * INTO STRICT policy FROM record_clock_policy WHERE tenant_id=NEW.tenant_id FOR UPDATE;
    SELECT * INTO prior FROM record_clock_samples WHERE tenant_id=NEW.tenant_id ORDER BY sample DESC LIMIT 1;
    IF NEW.sample <= prior.sample THEN RAISE EXCEPTION 'Out of order clock sample'; END IF;
    NEW.monitor := session_user;
    NEW.received_at := clock_timestamp();
    tolerance := interval '1 millisecond' * policy.max_skew_ms;
    SELECT count(*), min(value::timestamptz), max(value::timestamptz)
      INTO n, earliest, latest FROM jsonb_each_text(NEW.readings)
      WHERE key=ANY(policy.sources) AND btrim(key)<>'' AND value ~ '^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}([.][0-9]+)?Z$';
    NEW.healthy := NEW.synchronized AND n=cardinality(policy.sources)
        AND latest-earliest <= tolerance
        AND earliest >= NEW.received_at-tolerance AND latest <= NEW.received_at+tolerance
        AND NEW.received_at >= coalesce(prior.received_at,NEW.received_at);
    -- A healthy sample alone cannot clear a previous fault. Startup and
    -- missing heartbeat intervals also require independent review.
    NEW.incident := CASE WHEN NOT NEW.healthy OR prior.sample IS NULL
        OR NEW.received_at-prior.received_at > interval '1 second'*policy.max_age_seconds
        THEN NEW.sample ELSE prior.incident END;
    RETURN NEW;
END $$;
CREATE TRIGGER evaluate_clock BEFORE INSERT ON record_clock_samples
FOR EACH ROW EXECUTE FUNCTION evaluate_record_clock();

CREATE FUNCTION review_record_clock() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    policy record_clock_policy;
    latest record_clock_samples;
BEGIN
    SELECT * INTO STRICT policy FROM record_clock_policy WHERE tenant_id=NEW.tenant_id FOR UPDATE;
    SELECT * INTO STRICT latest FROM record_clock_samples WHERE tenant_id=NEW.tenant_id ORDER BY sample DESC LIMIT 1;
    NEW.reviewer := session_user;
    NEW.reviewed_at := clock_timestamp();
    IF latest.sample<>NEW.sample OR NOT latest.healthy OR latest.monitor=NEW.reviewer
        OR NEW.reviewed_at NOT BETWEEN latest.received_at AND latest.received_at+interval '1 second'*policy.max_age_seconds
    THEN RAISE EXCEPTION 'Independent review requires the latest healthy sample'; END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER review_clock BEFORE INSERT ON record_clock_reviews
FOR EACH ROW EXECUTE FUNCTION review_record_clock();
DO $$
DECLARE t text;
BEGIN
    FOREACH t IN ARRAY ARRAY['record_clock_faults','record_clock_samples','record_clock_policy','record_clock_reviews'] LOOP
        EXECUTE format('CREATE TRIGGER immutable_clock BEFORE UPDATE OR DELETE OR TRUNCATE ON %I FOR EACH STATEMENT EXECUTE FUNCTION reject_audit_mutation()',t);
    END LOOP;
END $$;
