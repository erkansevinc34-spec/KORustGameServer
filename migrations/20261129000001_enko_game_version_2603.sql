-- EnKo deployment target: advertise the v2603 client protocol version.
-- This changes only the configured/advertised version; packet compatibility is
-- covered separately by the version handshake and character-flow smoke tests.
UPDATE server_settings
SET game_version = 2603
WHERE server_no = 1;

DO $$
BEGIN
  IF NOT EXISTS (
    SELECT 1 FROM server_settings WHERE server_no = 1 AND game_version = 2603
  ) THEN
    RAISE EXCEPTION 'EnKo server_settings row 1 was not updated to version 2603';
  END IF;
END $$;
