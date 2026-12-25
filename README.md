# Imapfetch

Imapfetch is a fork from idlemail which is a clone of fetchmail, focused around more modern usage scenarios, such as the support for an arbitrary amount of IDLE connections for low forwarding latency.

The architecture of Imapfetch is fairly simple.
Split into sources, destinations, and the `MailHub`, which connects between them:

```
##########            ###########  mail due for reattempt ##############
# Source #  new mail  #         # <---------------------- #            #
# ------ # ---------> # MAILHUB #                         # RetryAgent #
#  src0  #            #         #  queue mail for retry   #            #
##########            ########### ----------------------> ##############
                     / \    ^
            deliver-/   \   |-sending failed
                   v     v  |
     ###############     ###############
     # Destination #     # Destination #
     # ----------- #     # ----------- #
     #    dst0     #     #    dst1     #
     ###############     ###############
```

* [Sources](#sources)
    * [Imap(Poll)](#ImapPoll)
    * [Imap(IDLE)](#ImapIDLE)
* [Destinations](#destinations)
    * [Smtp](#smtp)
    * [Exec](#exec)
* [Filters](#filters)
    * [Rspamd](#rspamd)
    * [Exec filter](#exec-filter)
* [RetryAgents](#RetryAgents)
    * [SQLite](#sqlite)

---

# Sources
Sources are (as the name states), the sources for incoming mails.
Imapfetch currently supports the following source implementations:

The hub supervises the IMAP sources every 10 seconds: each source reports a heartbeat, and a source whose worker thread died or whose heartbeat is stale is restarted automatically (logged as a warning). ImapIDLE additionally reconnects with exponential backoff (5 s up to 5 min).

## ImapPoll
This source uses the IMAP protocoll, by regularly polling for new unread mails in the whole source account recursively.
- Downloaded mails are marked as read
- Downloaded mails can optionally be deleted from the account

#### Configuration parameters
- **interval**: Interval in seconds with which to poll. (Bear in mind that the IMAP server might terminate and block connections, when polling is done too often). The larger this interval is chosen, the longer the delay between incoming incoming mails and their retrieval can be.
- `max_message_size` (optional): Maximum size of a mail in bytes. Larger mails are rejected without being downloaded and stay unread on the server (they are checked again on the next poll / start). Default: `102400` (100 KiB).

##  ImapIDLE
This source uses the IMAP protocoll's IDLE extension, and thus only works within one mailbox (folder) in the account. When it starts, all unread mails in the configured mailbox are downloaded. Then, the source enters the IDLE state - waiting for the IMAP server to notify Imapfetch about new mails. This, unforunately, only works within one mailbox, but allows the lowest possible delay between incoming mails and their retrieval.
- Downloaded mails are marked as read
- Downloaded mails can optionally be deleted from the account

#### Configuration parameters
- `path`: This is the path to the mailbox (folder) in the account, within which to wait/scan for incoming mails. Paths are `/` delimited. This limitation is due to the corresponding limitation of IMAP's IDLE extension.
- `renewinterval`: The interval with which the IDLE connection is refreshed. If this is too long, Imapfetch could be classified as inactive, thus regularly kicked out of the connection. This interval is used to refresh the connection with the IMAP server. A typical value here (from the original RFC) is 29 minutes `=~1700`.
- `max_message_size` (optional): Maximum size of a mail in bytes. Larger mails are rejected without being downloaded and stay unread on the server (they are checked again on the next poll / start). Default: `102400` (100 KiB).

# Destinations
Destinations are (as the name states), the destinations, to which the mails retrieved through the sources should be delivered.
Imapfetch currently supports the following destination implementations:

## Smtp
This destination uses the SMTP protocoll to deliver retrieved mails.
Bear in mind, that you will most probably have to use authenticated SMTP, to be able to deliver a mail, which was originally sent from *a* to *b*, into a destination account *c*.

#### Configuration parameters
- `encryption`: The encryption configuration
- `recipient`: Mail address to deliver the mails to on the destination server

## Exec
This destination uses a binary on the local filesystem to deliver the mail. One instance of the binary is spawned for each mail. The mail is piped into the stdin stream of the spawned binary.
The child process inherits the environment variables of imapfetch.
Additionally to that, imapfetch sets some custom environment variables with information about the mail:

#### Special Environment Variables
- `IMAPFETCH_SOURCE`: Set to the configured name of the source, from which the mail came
- `IMAPFETCH_DESTINATION`: Name of the destination for which the binary is executed. This e.g. allows re-using the same executable for multiple destinations, even if some specific logic is required per destination.

#### Configuration parameters
- `executable`: Path to the executable to spawn for each mail
- \[`arguments`\]: Optional string array of arguments to pass to the exectuable
- \[`environment`\]: Optional Hashmap (json object) of environment variables that should be set additionally to, or overwrite variables inherited from imapfetch's environment.

# Filters
Filters inspect each mail inside the `MailHub` before it is queued for delivery. They are defined in the `filters` section and assigned per source (ordered) in `filter_mappings`.
A mail dropped by a filter can instead be forwarded to specific destinations via the filter's `drop_to` (list of destination names, used in place of the source's normal mapping, e.g. a spam mailbox). Without `drop_to`, a dropped mail is treated as handled by its source (marked read / deleted as configured). If a filter fails (e.g. rspamd unreachable), the mail is not accepted and is fetched again later, so no mail is lost. Filters run synchronously in the hub, so keep their timeouts short.

## Rspamd
Sends the mail to rspamd's `/checkv2` HTTP endpoint. `X-Spam-Flag`, `X-Spam-Score` and `X-Spam-Action` headers are prepended to the mail; mails whose rspamd action is listed in `drop_actions` are dropped.
- `server`, \[`port`\] (default 11333)
- \[`password_ref`\]: Password reference into the secrets file
- \[`timeout`\]: Seconds, default 30
- \[`drop_actions`\]: Default `["reject"]`
- \[`drop_to`\]: Destinations receiving dropped mails instead of discarding them (also available on the exec filter)
- \[`greylist_to`\]: Destinations receiving mails with rspamd action `greylist` (tagged) instead of the regular ones; without it, greylisted mails are delivered normally
- \[`max_attempts`\]: If set (also on the exec filter), the filter is skipped after this many failed attempts for the same mail and the mail is delivered to the source's regular destinations unfiltered, with an `X-Imapfetch-Filter-Skipped: <filter name>` header added. Unset: retry indefinitely
- \[`drop_also_deliver`\] / \[`greylist_also_deliver`\]: Default `false`; if `true`, mails redirected by `drop_to` / `greylist_to` are additionally delivered to the source's regular destinations (the exec filter supports `drop_also_deliver`)

## Exec filter
Like the exec destination (`executable`, `arguments`, `environment`; `IMAPFETCH_SOURCE` and `IMAPFETCH_FILTER` are set), but the exit code decides: `0` accepts (non-empty stdout replaces the mail), `1` drops, anything else is an error.

## Configuration
Configuration of Imapfetch is done using a json configuration file.

Per-message receive and distribution logging is configured independently for each IMAP source with the `logging` option. Set it to `true` to log mail activity or `false` to disable those entries. Source lifecycle and error logs are unaffected. If omitted, it defaults to `true`.
For a complete example configuration file, have a look at `exampleconfig.json`.

### systemd watchdog
When run as a systemd service with `Type=notify` and `WatchdogSec=`, Imapfetch sends `READY=1`, and pings the watchdog only while all sources are healthy (worker alive and heartbeat fresh). If the hub hangs or a source keeps failing, systemd restarts the service:
```ini
[Service]
Type=notify
WatchdogSec=60
Restart=on-failure
```

### Secrets
Passwords and the retry database key are not stored in the configuration file. Instead, `auth` entries
reference a password by name (`"password_ref": "<name>"`), and the values live in a separate secrets file
passed with `-s`/`--secrets`:
```json
{
    "db_key": "long-random-passphrase",
    "passwords": { "<name>": "<password>" }
}
```
The secrets file must not be readable by group or others (`chmod 600`), otherwise Imapfetch refuses to start.
Keep it out of version control and backups of the database. See `exampleconfig.secrets.json`.

#### systemd credentials
Without `--secrets`, Imapfetch reads systemd credentials from `$CREDENTIALS_DIRECTORY`: the credential `db_key`
and one credential `password.<name>` per `password_ref`. Encrypt them (bound to the host's TPM2/key) with:
```
printf %s 'my password' | systemd-creds encrypt --name=password.trashmail1 - trashmail1.cred
```
and load them in the service unit:
```
[Service]
ExecStart=/usr/bin/imapfetch -c /etc/imapfetch/config.json
LoadCredentialEncrypted=password.trashmail1:/etc/imapfetch/trashmail1.cred
LoadCredentialEncrypted=db_key:/etc/imapfetch/db_key.cred
```
Credential contents are used verbatim, so avoid a trailing newline (use `printf %s`, not `echo`).

The overall structure of the configuration file is:
```
{
    "destinations": {
        // Map of <destination name> to <configuration>
        "<destination name>": {
            // config
        }
    },
    "sources": {
        // Map of <source name> to <configuration>
        "<source name>": {
            // config
        }
    },
    "mappings": {
        // Mappings that encode, to which destination the mails of which source are forwarded
        "<source name>": [
            // list of
            "<destination name>"
        ]
    },
    "retryagent": {
        "delay": 60,
        "path": "/var/lib/imapfetch/retries.sqlite"
    }
}
```

# RetryAgents
The SQLite RetryAgent is always started. It persists each fetched mail before acknowledging it
on the IMAP server and retains it until delivery succeeds. Temporary send failures are retried
after the configured delay.

If a mail should have been distributed to multiple destinations, of which only one failed, only the delivery to this destination will be attempted.

## SQLite
This agent stores each received mail and its destination in a SQLite database before it is
acknowledged on the IMAP server. The queued mail is retained across restarts and removed only
after successful delivery. Failed temporary deliveries are retried after the configured delay.
Permanent delivery failures remain in the database with a failed status and are not retried
automatically.
Mails with the same `Message-ID` are delivered only once per destination for 24 hours; this is also remembered across restarts (delivered IDs are kept in the database).
This provides at-least-once delivery: if a destination accepts a mail but the process crashes
before recording that success, the mail may be delivered again.
If `db_key` is set in the secrets file, the database is encrypted with SQLCipher (AES-256). Without it, the
database contains full mail contents in plaintext, so protect its filesystem permissions and backups accordingly.
An existing unencrypted database is encrypted automatically on the first start with a `db_key`; the plaintext file is replaced by the encrypted copy.

#### Configuration parameters
- `delay`: Amount of seconds to wait before retrying a failed delivery.
- `path`: Path to the SQLite database file. The database and its retry-mail table are created automatically.
- \[`logging`\]: Set to `false` to disable the per-mail retry log entries (queueing for retransmission, due for delivery, retry distribution). Lifecycle and error logs are unaffected. Defaults to `true`.
- \[`backup_path`\]: If set, a verified, consistent copy of the database is written there periodically (atomically replacing the previous one), and once more on orderly shutdown. The backup has the same encryption as the database. Disabled by default; place it on a different disk/host than `path`. The backup directory is created if missing; when running under systemd with `ProtectSystem=`, it must be writable (`ReadWritePaths=`). If the process panics, one last backup is attempted from a fresh connection, but only if the database passes an integrity check (so a damaged database never replaces the last good backup). To restore manually, stop Imapfetch and copy the backup over `path`. If the database is found corrupt on startup and a valid backup exists, it is restored automatically: the corrupt files are kept as `<path>.corrupt-<timestamp>*` and mails received after the backup are lost. Without a usable backup, startup fails and the database is left untouched.
- \[`backup_interval`\]: Seconds between backups. Defaults to `3600`.

```json
{
    "delay": 60,
    "path": "/var/lib/imapfetch/retries.sqlite",
    "backup_path": "/var/backups/imapfetch/retries.sqlite",
    "backup_interval": 3600
}
```