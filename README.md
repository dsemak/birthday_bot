# Birthday Bot

A Telegram bot that reminds group and private chats about birthdays at a
chosen time. It uses long polling and stores its data in SQLite. The binary
also provides subcommands for migrations, backups and health checks; data of
the v1 bot is imported once by `scripts/import-v1.py`.

The bot works in groups, supergroups and private chats. Channels are not
supported: the bot ignores them and stores nothing about them.

## Usage

Add the bot to a group, or open a private chat with it, and send `/start`.
In a group, only chat administrators can change the list; other members can
read the help and see upcoming birthdays. In a private chat you manage your
own list.

Add a record in one line:

```
/add John Smith, 15.03
/add Anna-Maria; 1.1.1990, @anna
```

Fields are separated by `,` or `;`. A date is `DD.MM`, `DD-MM`, `DD/MM` or
`D.M`, optionally followed by a year. The year and `@username` are optional.
`/add` without arguments starts a step-by-step wizard, which also works in
groups with privacy mode on.

### Commands

| Command | Description | Who |
|---|---|---|
| `/start` | Greeting and main menu | everyone |
| `/help` | Help for the commands available to you | everyone |
| `/menu` | Main menu | group admin, private chat owner |
| `/add [line]` | Add a birthday (one line or wizard) | group admin, private chat owner |
| `/list` | Paged list; tap a record to edit or delete it | group admin, private chat owner |
| `/upcoming` | The next 5 birthdays | everyone |
| `/find <text>` | Search by name or username | group admin, private chat owner |
| `/settings` | Reminders on/off, time zone, time, language, Feb 29 rule, early reminders, greeting template | group admin, private chat owner |
| `/import` | Import a `.json` or `.csv` file | group admin, private chat owner |
| `/export` | Export the list as JSON or CSV | group admin, private chat owner |
| `/cancel` | Cancel your current action | everyone |
| `/forget` | Delete all data of this chat | group admin, private chat owner |
| `/status` | Aggregated bot status | maintainer, private chat only |
| `/backup` | Database snapshot on the server | maintainer, private chat only |

The bot never replies to ordinary messages in a group and ignores unknown
commands there.

### Import file

CSV with the columns `name`, `date` (`DD.MM` or `DD-MM`), and the optional
`year` and `username`, in UTF-8. A JSON file produced by `/export` is also
accepted. Default limits: 256 KiB per file, 500 rows, one import per chat
every 5 minutes, 500 records per chat.

## Data and privacy

The bot stores what was added to a chat (names, birthdays, usernames, notes)
and the chat settings. It also keeps a delivery journal, a change journal
without personal data (90 days) and unfinished dialogs (10 minutes by
default). A chat row is created only on the first action with data.

Logs, `/status` and maintainer alerts contain no names, dates, usernames or
message texts.

`/forget` deletes everything stored for the chat and offers an export first.
If the bot is removed from a group, the group's data is deleted after 30 days
(`retention.removed_chat_days`). Deleted data can remain in backups for up to
`backup.max_age_days`.

## Installation

Requires Rust 1.92 or newer.

```sh
cargo build --release
```

1. Create a bot with `@BotFather` and get its token. The bot registers its
   command menus itself at start.
2. Copy [`config.example.toml`](config.example.toml) to
   `/etc/birthday_bot/config.toml`, or anywhere else and pass
   `--config <path>`. Set `maintainers`.
3. Provide the token in the `BOT_TOKEN` environment variable or in the file
   `telegram.token_file`, with mode `0600` or stricter.
4. Create the database: `birthday_bot migrate`, or start with
   `birthday_bot run --init`.

systemd and Docker deployment is described in
[`deploy/README.md`](deploy/README.md).

## Configuration

The configuration is TOML; [`config.example.toml`](config.example.toml) lists
every key with its default.

- Without `--config`, the bot reads `/etc/birthday_bot/config.toml`, then
  `./config.toml`.
- Only `maintainers` is required (`[]` disables maintainer features).
- Unknown keys are rejected at start.
- Any key can be overridden with an environment variable `BB__SECTION__KEY`,
  for example `BB__SCHEDULER__MODE=dry_run`.
- Only `run` needs the token.

## Subcommands

```
birthday_bot [--config <path>] <command>
```

| Command | Description |
|---|---|
| `run [--init]` | Run the bot and the reminder scheduler. Without `--init`, a missing database is an error. A populated database with pending migrations is refused; run `migrate` first. |
| `migrate` | Create the database if needed and apply migrations. A non-empty database is snapshotted first. |
| `backup` | Online snapshot into `backup.dir` and rotation by `keep` and `max_age_days`. Safe while the bot runs. |
| `healthcheck` | Exit 0 if the last scheduler tick is under 3 minutes old and the last backup under 26 hours old, otherwise 1. |

The bot also takes a daily snapshot at `backup.daily_at_utc` and sends
maintainers an alert, at most once an hour, when deliveries or backups fail.

Exit codes:

| Code | Meaning |
|---|---|
| 0 | success |
| 1 | error (configuration, database, bot, unhealthy) |
| 2 | invalid command line |
| 5 | the database is missing or has pending migrations |

### Importing from v1

Data of the old bot is moved once, from v1 to v2, with a standalone script
(Python 3, standard library only), with the bot stopped:

```sh
birthday_bot migrate
scripts/import-v1.py --db /var/lib/birthday_bot/bot.sqlite --file backup.json --dry-run
scripts/import-v1.py --db /var/lib/birthday_bot/bot.sqlite --file backup.json
```

The database must be migrated and must not have any chats yet; everything is
written in one transaction. `--waiting-policy enable-if-nonempty|enable|disable`
(default `enable-if-nonempty`) decides whether reminders are on for v1 chats
in a `Waiting*` state. Pass `--already-sent-today` when v1 has already sent
today's reminders, so v2 starts with tomorrow. Records that fail validation
are imported with the `needs_review` status; exact duplicates within a chat
are skipped. The script prints numbers only. Exit codes: 0 success, 1 I/O or
database error, 2 invalid command line or file structure, 3 the database is
missing, not migrated or not empty.

## Development

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
python3 -m unittest scripts/test_import_v1.py
```

## License

MIT.
