-- Server utilities, System mail preferences: which events the panel may mail, to customers and to
-- administrators. No row is "mail it" (the default); the inbox gets every notification anyway, and
-- other channels (webhooks) are not affected.
CREATE TABLE notification_mail_preferences (
    event_type text    PRIMARY KEY CHECK (event_type ~ '^[a-z][a-z0-9_]{1,62}$'),
    to_clients boolean NOT NULL DEFAULT true,
    to_admins  boolean NOT NULL DEFAULT true
);
