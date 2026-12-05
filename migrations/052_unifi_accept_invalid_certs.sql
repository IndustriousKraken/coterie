-- The UniFi client used to accept any TLS certificate. It now verifies
-- the controller's certificate like every other outbound client.
--
-- UniFi consoles ship with a self-signed certificate, and one reached by
-- LAN address cannot hold a publicly trusted one, so skipping the check
-- stays possible — as a setting an admin turns on for their controller,
-- off by default, instead of the behaviour of every install.
INSERT INTO app_settings (key, value, value_type, category, description, is_sensitive) VALUES
    ('unifi.accept_invalid_certs', 'false', 'boolean', 'unifi',
     'Accept a self-signed UniFi controller certificate (skips TLS verification)', 0);
