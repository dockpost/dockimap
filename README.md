# Dockimap

Connects [Dockpost](https://github.com/dockpost/dockpost), the open-source, add-on based mail
client, to almost any server:

- **Mail** over IMAP and SMTP, such as iCloud, Yahoo, GMX, Gmail with an app password, or a mailbox
  with a domain of your own.
- **Calendars, tasks and contacts** over CalDAV and CardDAV, with the same sign-in or on their own,
  such as from Nextcloud or Radicale.

It is add-on `dockpost.imap`, a WebAssembly component (`wasm32-wasip2`) that implements Dockpost's
provider interface, `dockpost:provider`. Dockpost connects, encrypts and signs in; this add-on
speaks the protocols from there and never sees a password
([ADR 21](https://github.com/dockpost/dockpost/blob/main/docs/decisions/0021-imap-providers-speak-over-connections-the-core-signs-in.md)).

## Before you sign in

Dockpost finds the servers for most addresses. Some providers want a setting first:

- **GMX and WEB.DE**: allow access by POP3 and IMAP in the web mail's settings.
- **T-Online**: set a password for e-mail programs in the customer centre.
- **iCloud, Yahoo and Gmail**: create an app password in the account's security settings, and use it
  in place of your own.

## Calendars, tasks and contacts

- Dockpost shows what the servers have. If they refuse the password that works for mail, the account
  has mail only.
- A change writes only what Dockpost shows. Photos, categories and everything else that
  Dockpost does not know stay as they are.
- Guests are invited by the server if it does that by itself (`calendar-auto-schedule`). For others
  Dockpost sends the mails from the same account
  ([ADR 32](https://github.com/dockpost/dockpost/blob/main/docs/decisions/0032-the-server-invites-guests-and-dockpost-only-where-it-does-not.md)).
- One occurrence of a series can be changed or removed without the others.
- Changes from other devices show with the next sync.
- Groups of contacts are not shown.
- Gmail's calendars and contacts are missing: Google does not take an app password for them.

The decisions behind it:
[ADR 24](https://github.com/dockpost/dockpost/blob/main/docs/decisions/0024-the-imap-provider-serves-calendars-tasks-and-contacts-over-dav.md).

## What depends on the server

- **Changes to old mail** made in another client show at once if the server has `CONDSTORE`, and
  within a day if not. The newest 500 messages of a folder are looked at more often.
- **New mail** shows within seconds in the inbox if the server has `IDLE`, else with the next sync.
- **The first words of older mail** are in the list only if the server has `PREVIEW`. Mail of the
  last 30 days has them everywhere.
- **Rules** are not offered, as IMAP has none.

## Development

```sh
cargo fmt --check && cargo clippy --locked --all-targets -- -D warnings && cargo test --locked
cargo deny --locked check
scripts/dist.sh   # builds the component into dist/, next to addon.toml
```

| File | What it does |
|---|---|
| `src/lib.rs` | the interfaces Dockpost calls, moving mail, listening for news |
| `src/session.rs` | a conversation with an IMAP server |
| `src/parse.rs` | reading its answers, all of them untrusted |
| `src/store.rs` | which message on the server each email's ID stands for |
| `src/sync.rs` | finding out what changed; search |
| `src/folders.rs` | folders, their roles and changes to them |
| `src/read.rs` | texts, attachments and headers |
| `src/send.rs` | writing messages, SMTP, drafts and copies |
| `src/dav.rs` | finding calendars and address books, and a copy of what is in them |
| `src/content.rs` | the lines that iCalendar and vCard files are made of |
| `src/ical.rs` | times, zones and series in calendar files |
| `src/calendar.rs`, `src/tasks.rs`, `src/contacts.rs` | reading and changing events, tasks and contacts |
| `src/guests.rs` | who is invited to an event, and what they answered |

`wit/provider.wit` is a copy of the contract in Dockpost's
[`wit/`](https://github.com/dockpost/dockpost/tree/main/wit); take a new version of it from
there when Dockpost changes it.

The tests against real servers are Dockpost's, as they run the component inside its core. From a
checkout of Dockpost next to this one, with Docker:

```sh
scripts/stalwart-test-server.sh && scripts/dovecot-test-server.sh && scripts/radicale-test-server.sh
DOCKPOST_IMAP_DIST=$PWD/../dockimap/dist \
  cargo test -p dockpost-core --test imap -- --ignored --test-threads 3
```

Stalwart has nearly every extension. Dovecot runs twice: as it is, and with few extensions and all
folders inside the inbox, as older servers do it. Radicale has calendars and contacts only. CI does the same with Dockpost's `main`.

Before a release, Dockpost's `scripts/test-mailbox.sh <address>...` does what a user does with
mailboxes at real providers, such as GMX and Gmail: it finds the servers, signs in, sends, moves
and searches. Use mailboxes made for this.

A released Dockpost installs a `dockpost.*` add-on only when it is signed with the project
key, so a package built here does not install there. Development builds take it instead:

```sh
DOCKPOST_LOCAL_ADDONS=../dockimap/dist npm run tauri dev   # in ../dockpost
```

## Releasing

1. Set `version` in `addon.toml` and commit it.
2. Tag the commit `v` plus that version and push the tag.
3. `.github/workflows/release.yml` tests and builds the component, signs the package with
   Dockpost's project key (the Actions secret `ADDON_SIGNING_KEY`) and publishes it as a
   release. Its summary shows the version's entry: add it under `dockpost.imap` in
   Dockpost's `registry/v2/index.json` in a pull request.

## Licence

[MPL-2.0](LICENSE).
