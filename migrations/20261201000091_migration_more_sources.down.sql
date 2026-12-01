DELETE FROM migration_transfers
 WHERE source_type NOT IN ('cpanel', 'cyberpanel', 'openpanel', 'builtpanel_archive');
ALTER TABLE migration_transfers DROP CONSTRAINT migration_transfers_source_type_check;
ALTER TABLE migration_transfers ADD CONSTRAINT migration_transfers_source_type_check
    CHECK (source_type IN ('cpanel', 'cyberpanel', 'openpanel', 'builtpanel_archive'));
