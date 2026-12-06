-- Birthday Bot v2: initial schema.
--
-- Frozen: later changes go into new migrations only. Instants are INTEGER
-- unix seconds UTC, local dates TEXT 'YYYY-MM-DD'. Connection pragmas are
-- set by the storage on every connection, not here.

CREATE TABLE meta (
  key   TEXT PRIMARY KEY,
  value TEXT NOT NULL
) STRICT;

CREATE TABLE chats (
  chat_id               INTEGER PRIMARY KEY,
  kind                  TEXT    NOT NULL CHECK (kind IN ('private','group','supergroup','channel')),
  status                TEXT    NOT NULL DEFAULT 'active'
                                CHECK (status IN ('active','bot_removed','migrated')),
  status_reason         TEXT,                     -- reason code
  status_changed_at     INTEGER,
  migrated_to           INTEGER,                  -- no FK: the target chat may appear later
  notifications_enabled INTEGER CHECK (notifications_enabled IS NULL OR notifications_enabled IN (0,1)),
                                                  -- NULL = never set; treated as off
  timezone              TEXT    NOT NULL DEFAULT 'Europe/Moscow' CHECK (length(timezone) BETWEEN 1 AND 64),
  notify_minute         INTEGER NOT NULL DEFAULT 600 CHECK (notify_minute BETWEEN 0 AND 1439),
  feb29_policy          TEXT    NOT NULL DEFAULT 'feb28' CHECK (feb29_policy IN ('feb28','mar1')),
  language              TEXT    NOT NULL DEFAULT 'ru' CHECK (language IN ('ru','en')),
  template              TEXT    CHECK (template IS NULL OR length(template) <= 1000),
  last_processed_date   TEXT,                     -- last local date whose slots are fully processed
  origin                TEXT    NOT NULL DEFAULT 'v2' CHECK (origin IN ('v2','legacy')),
  hints_shown           INTEGER NOT NULL DEFAULT 0,  -- bit mask of one-time hints
  created_at            INTEGER NOT NULL,
  updated_at            INTEGER NOT NULL
) STRICT;
CREATE INDEX chats_status_idx ON chats(status, notifications_enabled);

CREATE TABLE notify_offsets (            -- row 0 is inserted with the chat row
  chat_id     INTEGER NOT NULL REFERENCES chats(chat_id) ON DELETE CASCADE,
  days_before INTEGER NOT NULL CHECK (days_before IN (0,1,3,7)),
  PRIMARY KEY (chat_id, days_before)
) STRICT;

CREATE TABLE birthdays (
  id               INTEGER PRIMARY KEY,
  chat_id          INTEGER NOT NULL REFERENCES chats(chat_id) ON DELETE CASCADE,
  name             TEXT    NOT NULL CHECK (length(name) >= 1),  -- length limit is enforced by the domain
  name_key         TEXT    NOT NULL,         -- lowercased, spaces collapsed; for duplicates and search
  day              INTEGER CHECK (day BETWEEN 1 AND 31),
  month            INTEGER CHECK (month BETWEEN 1 AND 12),
  year             INTEGER CHECK (year BETWEEN 1900 AND 2100),  -- coarse bound; CHECK cannot call now()
  source           TEXT    NOT NULL CHECK (source IN ('input','file','legacy')),  -- only 'input' counts toward the hourly limit
  username         TEXT    CHECK (username IS NULL OR length(username) BETWEEN 5 AND 32),
  notes            TEXT    CHECK (notes IS NULL OR length(notes) <= 100),
  status           TEXT    NOT NULL DEFAULT 'ok' CHECK (status IN ('ok','needs_review')),
  review_reason    TEXT,                     -- problem code
  warnings         TEXT,                     -- non-blocking codes, comma-separated
  date_set_at      INTEGER NOT NULL,         -- when the date was last set; legacy = 0
  created_by       INTEGER,                  -- Telegram user_id, no FK
  created_at       INTEGER NOT NULL,
  updated_at       INTEGER NOT NULL,
  CHECK (status = 'needs_review' OR (day IS NOT NULL AND month IS NOT NULL)),
  CHECK (status = 'ok' OR review_reason IS NOT NULL)
) STRICT;
CREATE INDEX birthdays_chat_date_idx ON birthdays(chat_id, month, day);
CREATE INDEX birthdays_chat_name_idx ON birthdays(chat_id, name_key);   -- not unique: duplicates are allowed
CREATE INDEX birthdays_date_idx      ON birthdays(month, day) WHERE status = 'ok';

CREATE TABLE dialogs (
  chat_id           INTEGER NOT NULL REFERENCES chats(chat_id) ON DELETE CASCADE,
  user_id           INTEGER NOT NULL,
  kind              TEXT    NOT NULL,      -- dialog kind, e.g. 'add'
  step              TEXT    NOT NULL,
  payload           TEXT    NOT NULL DEFAULT '{}' CHECK (length(payload) <= 400000),  -- JSON
  nonce             TEXT    NOT NULL,      -- 8 base32 characters
  prompt_message_id INTEGER,               -- the prompt message (ForceReply)
  expires_at        INTEGER NOT NULL,
  PRIMARY KEY (chat_id, user_id)
) STRICT;
CREATE INDEX dialogs_expires_idx ON dialogs(expires_at);

CREATE TABLE deliveries (                  -- one message (possibly in parts) to a chat
  id               INTEGER PRIMARY KEY,
  chat_id          INTEGER NOT NULL REFERENCES chats(chat_id) ON DELETE CASCADE,
  slot_date        TEXT    NOT NULL,       -- local date of the slot
  due_at           INTEGER NOT NULL,       -- slot instant; for the lag metric
  sent_at          INTEGER,                -- when the last part was sent
  status           TEXT    NOT NULL CHECK (status IN ('sending','sent','retry','failed')),
  attempts         INTEGER NOT NULL DEFAULT 0,
  next_attempt_at  INTEGER,
  parts_sent       INTEGER NOT NULL DEFAULT 0,   -- sent parts are never resent
  last_error       TEXT,                   -- classification code, never the response text
  created_at       INTEGER NOT NULL,
  updated_at       INTEGER NOT NULL
) STRICT;
CREATE INDEX deliveries_pending_idx ON deliveries(status, next_attempt_at) WHERE status IN ('sending','retry');

CREATE TABLE delivery_items (              -- idempotency key of reminders
  delivery_id     INTEGER NOT NULL REFERENCES deliveries(id) ON DELETE CASCADE,
  chat_id         INTEGER NOT NULL,
  birthday_id     INTEGER NOT NULL REFERENCES birthdays(id) ON DELETE CASCADE,
  occurrence_date TEXT    NOT NULL,        -- this year's birthday, after the Feb 29 rule
  days_before     INTEGER NOT NULL,
  UNIQUE (chat_id, birthday_id, occurrence_date, days_before)
) STRICT;
CREATE INDEX delivery_items_delivery_idx ON delivery_items(delivery_id);

-- change log without personal data; kept for 90 days (ops::retention)
CREATE TABLE change_log (
  id            INTEGER PRIMARY KEY,
  ts            INTEGER NOT NULL,
  chat_id       INTEGER NOT NULL REFERENCES chats(chat_id) ON DELETE CASCADE,
  actor_user_id INTEGER,                   -- NULL: anonymous admin or CLI
  action        TEXT    NOT NULL CHECK (action IN ('add','edit','delete','import','settings','notifications')),
  entity_id     INTEGER                    -- birthdays.id, no FK: the record may be deleted
) STRICT;
CREATE INDEX change_log_chat_ts_idx ON change_log(chat_id, ts);
CREATE INDEX change_log_ts_idx      ON change_log(ts);
