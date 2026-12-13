CREATE TABLE preferences (
    section TEXT PRIMARY KEY,
    value TEXT NOT NULL CHECK (json_valid(value))
) STRICT;

CREATE TABLE operations (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    resource TEXT NOT NULL UNIQUE,
    kind TEXT NOT NULL,
    committing INTEGER NOT NULL DEFAULT 0 CHECK (committing IN (0, 1))
) STRICT;
