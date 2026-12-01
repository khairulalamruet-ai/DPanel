-- Import menu: transfers from Webuzo (and the other panels the menu names, as they come).
ALTER TABLE migration_transfers DROP CONSTRAINT migration_transfers_source_type_check;
ALTER TABLE migration_transfers ADD CONSTRAINT migration_transfers_source_type_check
    CHECK (source_type IN ('cpanel', 'cyberpanel', 'openpanel', 'builtpanel_archive',
                           'webuzo', 'cwp', 'directadmin', 'vestacp', 'plesk', 'interworx', 'ispconfig'));
