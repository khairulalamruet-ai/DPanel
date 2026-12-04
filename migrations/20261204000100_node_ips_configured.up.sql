-- T20.03: addresses the panel puts on the node's interfaces itself (`set_panel_addresses`), and
-- why the node could not, when it could not.
ALTER TABLE node_ips
    ADD COLUMN configured   boolean NOT NULL DEFAULT false,
    ADD COLUMN config_error text
        CONSTRAINT node_ips_config_error_len CHECK (config_error IS NULL OR length(config_error) <= 300),
    ADD CONSTRAINT node_ips_configured_interface CHECK (NOT configured OR interface IS NOT NULL);
