-- T05.21: what is shown next to a certificate in the SSL overview: the kind of its key
-- (p256, p384, rsa2048, rsa4096...) and the names it covers. Both come from the certificate
-- itself (reported by the node, or read from an upload); neither is secret.
ALTER TABLE certificates
    ADD COLUMN key_type text
        CONSTRAINT certificates_key_type_format CHECK (key_type ~ '^[a-z0-9]{1,16}$'),
    ADD COLUMN names text[] NOT NULL DEFAULT '{}'
        CONSTRAINT certificates_names_count CHECK (cardinality(names) <= 100);
