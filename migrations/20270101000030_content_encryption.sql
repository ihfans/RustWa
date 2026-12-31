-- Contents of messages and media files are encrypted per tenant.
-- See docs/adr/0009-content-encryption-retention.md.
--
-- This is the "expand" step. SQL cannot encrypt, so the worker encrypts older rows in batches and
-- clears their plaintext; until then readers accept both. A later release drops the plaintext
-- columns once no row uses them.
--
-- Every ciphertext is 58 bytes longer than its plaintext.

ALTER TABLE messages
    ALTER COLUMN payload DROP NOT NULL,
    ADD COLUMN encrypted_payload bytea
        CHECK (octet_length(encrypted_payload) BETWEEN 58 AND 1048576 + 58),
    ADD COLUMN encrypted_sender_name bytea
        CHECK (octet_length(encrypted_sender_name) BETWEEN 58 AND 1024 + 58),
    ADD CONSTRAINT messages_one_payload CHECK (num_nonnulls(payload, encrypted_payload) = 1),
    ADD CONSTRAINT messages_one_sender_name
        CHECK (num_nonnulls(sender_name, encrypted_sender_name) <= 1);

ALTER TABLE conversations
    ADD COLUMN encrypted_display_name bytea
        CHECK (octet_length(encrypted_display_name) BETWEEN 58 AND 1024 + 58),
    ADD CONSTRAINT conversations_one_display_name
        CHECK (num_nonnulls(display_name, encrypted_display_name) <= 1);

-- The hash of a request is encrypted as well: a short message could be guessed from it.
ALTER TABLE idempotency_keys
    ALTER COLUMN request_hash DROP NOT NULL,
    ADD COLUMN encrypted_request_hash bytea
        CHECK (octet_length(encrypted_request_hash) = 32 + 58),
    ADD COLUMN encrypted_response bytea CHECK (octet_length(encrypted_response) >= 58),
    ADD CONSTRAINT idempotency_keys_one_request_hash
        CHECK (num_nonnulls(request_hash, encrypted_request_hash) <= 1),
    ADD CONSTRAINT idempotency_keys_one_response
        CHECK (num_nonnulls(response, encrypted_response) <= 1);

ALTER TABLE media_files
    ADD COLUMN encrypted_file_name bytea
        CHECK (octet_length(encrypted_file_name) BETWEEN 58 AND 1024 + 58),
    -- What the object storage holds.
    -- PLAIN: the file as it is, under the old key.
    -- REPLACED: encrypted under the new key, the old object is still to be removed.
    -- ENCRYPTED: encrypted under the new key only.
    ADD COLUMN object_format text NOT NULL DEFAULT 'PLAIN'
        CHECK (object_format IN ('PLAIN', 'REPLACED', 'ENCRYPTED')),
    ADD CONSTRAINT media_files_one_file_name
        CHECK (num_nonnulls(file_name, encrypted_file_name) <= 1);
COMMENT ON COLUMN media_files.size_bytes IS 'Size of the file before encryption; quotas count this';
COMMENT ON COLUMN media_files.sha256 IS 'Hash of the object as it is stored, so of the ciphertext unless object_format is PLAIN';

-- A file that is gone has no name. Until now a failed upload kept it.
SELECT set_config('app.platform', 'on', true);
UPDATE media_files SET file_name = NULL
WHERE status IN ('DELETING', 'DELETED') AND file_name IS NOT NULL;
SELECT set_config('app.platform', '', true);
ALTER TABLE media_files
    ADD CONSTRAINT media_files_deleted_without_name CHECK
        (status NOT IN ('DELETING', 'DELETED') OR num_nonnulls(file_name, encrypted_file_name) = 0);

-- What the worker still has to encrypt. Empty afterwards.
CREATE INDEX messages_plaintext_idx ON messages (tenant_id, id)
    WHERE payload IS NOT NULL OR sender_name IS NOT NULL;
CREATE INDEX conversations_plaintext_idx ON conversations (tenant_id, id)
    WHERE display_name IS NOT NULL;
CREATE INDEX idempotency_keys_plaintext_idx ON idempotency_keys (tenant_id, id)
    WHERE request_hash IS NOT NULL OR response IS NOT NULL;
CREATE INDEX media_files_plaintext_idx ON media_files (tenant_id, id)
    WHERE status = 'READY' AND (file_name IS NOT NULL OR object_format <> 'ENCRYPTED');

-- New rows may not hold plaintext. A plain NOT VALID constraint would also refuse to update the
-- older rows, for example their status, so the constraints name the moment from which they count.
-- The tables are locked by now, so nothing slips in between.
DO $$
DECLARE
    since text := quote_literal(clock_timestamp());
BEGIN
    EXECUTE 'ALTER TABLE messages ADD CONSTRAINT messages_no_new_plaintext CHECK
        ((payload IS NULL AND sender_name IS NULL) OR created_at < ' || since || ')';
    EXECUTE 'ALTER TABLE conversations ADD CONSTRAINT conversations_no_new_plaintext CHECK
        (display_name IS NULL OR created_at < ' || since || ')';
    EXECUTE 'ALTER TABLE idempotency_keys ADD CONSTRAINT idempotency_keys_no_new_plaintext CHECK
        ((request_hash IS NULL AND response IS NULL) OR created_at < ' || since || ')';
    EXECUTE 'ALTER TABLE media_files ADD CONSTRAINT media_files_no_new_plaintext CHECK
        ((file_name IS NULL AND object_format <> ''PLAIN'') OR created_at < ' || since || ')';
END
$$;
