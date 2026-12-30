# Keep folders in memory

Our tests do not run the commands on this page.

`fmem monitor` keeps whole folders in memory. Point it at a folder once. From
then on the notes, code, configuration and logs in it are found by `search`, and
stay right as files are added, edited, renamed and deleted.

```sh
fmem monitor ~/notes
```

It shows what it will read and where the text will be sent, and asks before it
reads anything. Then it shows the import until all text is in memory.

## What you can do

| Command | What it does |
|---|---|
| `fmem monitor <folder>...` | Add folders. Adding one again checks it again |
| `fmem monitor <folder> --files '*.md'` | Read only files that match. Repeat `--files` for more patterns |
| `fmem monitor list` | State, how much is stored, what was skipped and why, and any problem |
| `fmem monitor pause <n>` | Read no more changes. What is stored is still found |
| `fmem monitor resume <n>` | Read changes again, starting with those made meanwhile |
| `fmem monitor remove <n>` | Delete what is stored of the folder. The files are not touched |

`<n>` is the number in the list. The folder's path works too. `--yes` answers the
question, for scripts. `list --json` prints JSON. A folder that is itself called
`list` is written `./list`.

A pattern without `/` matches file names anywhere in the folder. One with `/`
matches the path from the folder, so `docs/**/*.md` is everything below `docs`.
`--files` replaces the patterns given before. To read everything again, add the
folder once more with `--files '*'`; without `--files` the patterns stay.

Agents can list folders with the `folders` tool. They cannot add one: only
someone who can run commands on the computer can.

## What is read

Everything that is UTF-8 text: Markdown, plain text, source code, configuration,
JSON, logs. Files up to 2 MiB are read as a whole. Logs (`.log`, `.log.1`,
`.jsonl`, `.ndjson`) have no size limit and are read in parts, so a line added to
a large log does not read the log again. Other files do not wait for a large log:
it is read in turns with them, and the list says "being read" until it is in.

These are skipped, and `fmem monitor list` counts them by reason:

- files and folders whose name starts with a dot
- what `.gitignore` or `.fmemignore` files in the folder name. `.fmemignore` has the
  same syntax and is for files that git keeps and memory should not. If such a file
  cannot be read, is a link or is longer than 1 MiB, its folder is not read at all
- installed packages and build output, such as `node_modules`, or `target` beside a
  `Cargo.toml`
- lock files and other generated files
- copies that editors leave: `*~`, `#*#`, `*.bak`, `*.orig`, `*.swp`, `*.swo`
- formats that are not text: PDF, Office documents, images, audio, archives
- files with names that usually hold secrets, such as `.env`, `*.pem`, `id_rsa` and
  `credentials.json`
- symbolic links, other volumes inside the folder, and cloud files that are not
  downloaded

A hard link is not a link in this sense but a second name of the same file. If the
folder holds one, the file is read, wherever its other name is.

An ignore file applies to the folder it is in and to everything below. One *above*
the monitored folder does not apply: if you monitor `project/docs`, copy the rules
you need from `project/.gitignore` to `project/docs/.fmemignore`.

These folders are refused: your home folder as a whole, `~/.config` and `~/Library`
as a whole, folders that hold credentials (`~/.ssh`, `~/.gnupg`, `~/.aws`, `~/.kube`,
`~/.config/gh` and others like them), system folders (`/etc`, `/bin`, `/System` and
others) with everything in them, shared ones (`/`, `/usr`, `/var`, `/opt`,
`/Library`, `/Applications`, `/Volumes`) as a whole, and memory's own folder. Up to
16 folders can be added, and they may not overlap.

### Secrets

Passwords, keys and tokens that are recognized are replaced with `[redacted]` before
anything is stored or sent. Not all of them can be. **If a folder holds passwords in
a form that is not recognized, leave the files out with `.fmemignore`, or do not add
the folder.**

A secret is recognized by its own form or by the name written with it. Such a name
contains `password`, `passwd`, `passphrase` or `credential`, or has one of these as a
word: `secret`, `token`, `apikey`, `api key`, `access key`, `private key`,
`signing key`, `encryption key`, `session key`. `db_password`, `API key` and
`accessToken` are such names.

| In | Replaced |
|---|---|
| All files | Keys of a known form: cloud keys, access tokens, private keys, passwords in addresses (`postgres://user:hunter2@host`), random strings of 32 characters or more that mix capitals, small letters and digits |
| Notes | A value after its name and `:` or `=` on the same line: `WiFi password: hunter2`, `**Password:** hunter2`, `Password for the router: hunter2`, `The password is: hunter2`, `API key = hunter2`, `--password hunter2` |
| Configuration and logs | Every value with such a name: `db_password: hunter2`, `"password": "hunter2"`, `"passwords": ["hunter2"]`, `<password>hunter2</password>`. In a log, what follows the bare word `token` goes only if it looks like one, because of messages such as "unexpected token: }" |
| Source code | Text in quotes: `password = "hunter2"`, `password := "hunter2"`, `const password: string = "hunter2"`, `'password' => 'hunter2'`. Without quotes as a shell reads it: `PASSWORD=hunter2` |

**These are stored as they are:**

- a value with another name, or with none: `pw: hunter2`, `pin: 4711`, names in other
  languages (`Passwort: hunter2`)
- a password without `:` or `=`: on a line of its own, in a table column, in a
  sentence (`the password is hunter2`)
- in notes, a passphrase that reads like a sentence:
  `Password: the quick brown fox`. If a word such as `is`, `for` or `and` comes later
  in it, only the words before that go
- in code, arguments: `login("bob", "hunter2")`
- in configuration, values in a group whose own names do not say what they are:
  `passwords: {mail: hunter2}`
- random strings without a known form or name that lack capitals, small letters or
  digits, such as hexadecimal ones, which are mostly checksums. Of those that have
  all three, about 1 in 250 is taken for an ordinary name

In notes and code comments, what follows such a name is kept when it plainly is no
password: a sentence ("Password: must have at least 12 characters"), a placeholder
(`<your password>`, `$PASSWORD`) or code. If the value is followed by an
explanation, only the value goes. `fmem monitor list` says how many secrets were
removed from each folder.

## Where the text goes

- to the Ferrosa database in `[ferrosa] contact_points`
- to the embedding server in `[embeddings]`, which turns it into vectors
- passages that a search finds: to the model in `[judge]`, if that is enabled, and to
  the agent that searched and the model it uses

With the template configuration the first three are on your own computer. If the
database is shared, everyone who uses your tenant can find the text.

## When files change

| What happens | What memory does |
|---|---|
| A file is edited | Only the passages that changed are replaced |
| A file or folder is renamed or moved in the folder | It is found under the new name. Nothing is read again |
| A file is deleted | Its passages are deleted. If it comes back, it is read again |
| A file cannot be read for now | What is stored is kept |
| The folder is gone, or its disk is not mounted | Everything is kept, and the list says the folder is unavailable |
| A check fails, for example because the database does not answer | Everything is kept, the list says so with the reason, and it is tried again |

Changes are picked up within a few seconds, and everything is checked once an hour
in case the system did not report one. Where the system reports no changes, as on
some network drives, everything is checked every five minutes instead; the list
says so. On Linux the number of folders the system can watch is limited
(`fs.inotify.max_user_watches`); past the limit the same applies.

Two changes take longer to notice:

- An edit in the middle of a log that is longer than 16 MiB, if the log also grew
  since it was last checked. The hourly check finds it. Edits in shorter logs, and
  those that leave the length as it was, are found at once.
- A change of a file that has or had a second name (a hard link). The system
  reports it for one of the names at most, so such files are looked at every ten
  seconds, or less often if there are very many.

New text is found by its words at once, and by its meaning once its vectors are
stored. Search by meaning is approximate and can miss a passage that shares no word
with the question, most of all in a folder that also holds large logs. The first
import of a large folder can keep the embedding server busy for a while. If the
embedding server does not answer, text is still found by its words, the list names
the problem, and vectors follow when it answers.

### A memory server has to run

Changes are read by the memory server, the one your agent starts or one that serves
HTTP. While none runs nothing is read, and the next one catches up when it starts.
With several running, one of them reads the folders and another takes over when it
ends. `fmem monitor list` says whether one is reading now.

The folder must be on the same computer as the server. With a memory server on
another computer, run `fmem monitor` there.

## How it is found

A result from a folder has a `location` with the folder, the file and the lines:

```json
{
  "content": "## Budget\n\nThe crane costs 40 000 per month.",
  "location": {
    "folder": "notes",
    "file": "plans/2026/harbor.md",
    "path": "/home/you/notes/plans/2026/harbor.md",
    "lines": "3-5"
  }
}
```

The file's name and path are searched too. A search returns at most half its results
from folders unless there is nothing else to fill the page, so a large folder does
not push out what you told memory yourself. A search limited to one session leaves
folders out.

## Forget a passage

Ask your agent to forget it. `forget` proposes passages of folders together with
other memories, and forgets those you confirm. The file is not changed. The passage
is gone at once. If the same text is in other files of the folder, it leaves those
within a few seconds, when the folder's next check has read them. From then on it
stays out of memory: after an edit elsewhere in the file, a restart, a rename, a
copy of the file in the same folder, or removing and adding the folder.

`restore` brings a passage back, by reading it from its file. A passage that was
forgotten permanently (`mode: "hard"`) cannot be restored. Changing the text itself
makes it new text, which is stored.

Results that an agent has already seen, or saved elsewhere, are not forgotten with
it.

## Stop

`fmem monitor remove <n>` stops one folder and deletes what is stored of it. To stop
all reading and keep what is stored, put this in the server's configuration and
restart it:

```toml
[monitor]
enabled = false
```

## Files on your computer

The text is in the database. Beside the server's configuration file there is a
directory named after it, `ferrosa-memory.folders`, with one small file per
folder: the permission to read it. Deleting such a file stops the reading and leaves
what is stored; the folder is then listed without a permission and can still be
removed. Keep the directory when you move the configuration, so that a folder keeps
its identity.

## If something is wrong

**On macOS a folder is unavailable with "Operation not permitted".** macOS protects
Desktop, Documents, Downloads and iCloud Drive. Allow the program that starts the
memory server (your terminal, editor or agent) under System Settings, Privacy &
Security, Files and Folders.

**A file is not found.** Look for its reason in `fmem monitor list`, which counts
what is skipped by reason and names a few. If a rule in an ignore file is the
reason, `git check-ignore -v <file>` says which one, for `.gitignore` files.

**A folder is "FAILING".** The reason is in the list below it. It is tried again
within five minutes at the latest, and what is stored is still found.

**The folder "is not the folder that was added".** Another folder has taken its
place, usually an empty mount point. Mount the disk. If the new content is what you
want, remove the folder and add it again.
