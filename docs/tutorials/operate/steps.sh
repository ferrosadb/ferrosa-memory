#!/usr/bin/env bash
# The commands of operate.adoc, in page order. CI runs them as written.

# tag::doctor[]
export PATH="$HOME/.ferrosa-memory/bin:$PATH"
fmem doctor
# end::doctor[]

# tag::versions[]
~/.ferrosa-memory/bin/ferrosa-memory-mcp --version
fmem --version
# end::versions[]

# tag::upgrade[]
curl -fsSL https://raw.githubusercontent.com/ferrosadb/ferrosa-memory/main/scripts/install.sh | bash
fmem doctor
# end::upgrade[]

# tag::old-memories[]
curl -LsSf https://astral.sh/uv/install.sh | sh
~/.local/bin/uvx --quiet --python 3.14 cqlsh -u ferrosa_admin -p ferrosa_admin 127.0.0.1 -e "
  SELECT tenant_id, entity_type, entity_name, context_snippet FROM agent_memory.entity_store" > ~/old-memories.txt
# end::old-memories[]

# tag::stop-linux[]
systemctl --user stop ferrosa.service
# end::stop-linux[]

# tag::stop-macos[]
database=$(launchctl print "gui/$(id -u)/com.ferrosadb.ferrosa" | awk '$1 == "pid" {print $3}')
launchctl bootout "gui/$(id -u)/com.ferrosadb.ferrosa"
caffeinate -w "${database:?the database was not running}"
# end::stop-macos[]

# tag::broken[]
fmem doctor --harness codex
# end::broken[]

# tag::backup[]
umask 077
tar -C "$HOME" -czf ~/memory-backup.tar.gz .ferrosa/data .ferrosa/config .ferrosa-memory/config
tar -tzf ~/memory-backup.tar.gz | grep tenant-id
# end::backup[]

# tag::start-linux[]
systemctl --user start ferrosa.service
# end::start-linux[]

# tag::start-macos[]
launchctl bootstrap "gui/$(id -u)" ~/Library/LaunchAgents/com.ferrosadb.ferrosa.plist
# end::start-macos[]

# tag::started[]
curl -fs --retry 60 --retry-delay 1 --retry-connrefused -o /dev/null http://127.0.0.1:9090/readyz
# end::started[]

# tag::after-backup[]
python3 ~/ask-memory.py ingest \
  entity_type=fact \
  entity_name="stored after the backup" \
  content="This entry is not in the backup."
python3 ~/ask-memory.py list entity_type=fact | sort -k 3
# end::after-backup[]

# tag::stop-again-linux[]
systemctl --user stop ferrosa.service
# end::stop-again-linux[]

# tag::stop-again-macos[]
database=$(launchctl print "gui/$(id -u)/com.ferrosadb.ferrosa" | awk '$1 == "pid" {print $3}')
launchctl bootout "gui/$(id -u)/com.ferrosadb.ferrosa"
caffeinate -w "${database:?the database was not running}"
# end::stop-again-macos[]

# tag::restore[]
mv ~/.ferrosa/data ~/.ferrosa/data.before-restore
tar -C "$HOME" -xzf ~/memory-backup.tar.gz
# end::restore[]

# tag::start-again-linux[]
systemctl --user start ferrosa.service
# end::start-again-linux[]

# tag::start-again-macos[]
launchctl bootstrap "gui/$(id -u)" ~/Library/LaunchAgents/com.ferrosadb.ferrosa.plist
# end::start-again-macos[]

# tag::restored[]
curl -fs --retry 60 --retry-delay 1 --retry-connrefused -o /dev/null http://127.0.0.1:9090/readyz
python3 ~/ask-memory.py list entity_type=fact
# end::restored[]

# tag::new-password[]
~/.ferrosa/bin/ferrosa-ctl auth set-password --force --user ferrosa_admin
# end::new-password[]

# tag::settings-password[]
python3 - <<'EOF'
import getpass, glob, os, re

word = getpass.getpass("New password of ferrosa_admin: ")
value = '"' + word.replace("\\", "\\\\").replace('"', '\\"') + '"'
for path in glob.glob(os.path.expanduser("~/.ferrosa-memory/config/*.toml")):
    with open(path) as file:
        text = file.read()
    if "[ferrosa]" in text:
        text = re.sub(r"(?m)^(password|admin_password) = .*", lambda line: f"{line[1]} = {value}", text)
        os.chmod(path, 0o600)
        with open(path, "w") as file:
            file.write(text)
print("The new password is in the configuration of Ferrosa Memory.")
EOF
# end::settings-password[]

# tag::password-works[]
fmem doctor --harness claude-code
# end::password-works[]

# tag::remove-agents[]
claude mcp remove ferrosa-memory -s user
codex mcp remove ferrosa-memory
# end::remove-agents[]

# tag::doctor-removed[]
fmem doctor --harness claude-code
# end::doctor-removed[]

# tag::uninstall[]
rm -r ~/.ferrosa-memory/bin ~/.ferrosa-memory/share ~/.ferrosa-memory/logs
ls ~/.ferrosa-memory
# end::uninstall[]
