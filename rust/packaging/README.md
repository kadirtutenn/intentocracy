# intentocracyd under launchd (macOS)

`com.intentocracy.daemon.plist` runs `intentocracyd` at login (RunAtLoad) and restarts it if it exits (KeepAlive, 10 s throttle).
launchd does not expand `~` or `$HOME`, so the file carries a `__HOME__` placeholder that the install step replaces.
The daemon listens on 127.0.0.1:7341 only; the token is written to `~/.intentocracy/control.token` (0600).
`PATH` includes the usual agent CLI locations (`claude`, `codex`, `agy`); extend it in the plist if yours live elsewhere.

## Install

```sh
cd rust && cargo build --release --bin intentocracyd
mkdir -p ~/.intentocracy/bin ~/.intentocracy/logs ~/Library/LaunchAgents
install -m 755 target/release/intentocracyd ~/.intentocracy/bin/intentocracyd
sed "s|__HOME__|$HOME|g" packaging/com.intentocracy.daemon.plist > ~/Library/LaunchAgents/com.intentocracy.daemon.plist
plutil -lint ~/Library/LaunchAgents/com.intentocracy.daemon.plist
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.intentocracy.daemon.plist
curl -s 127.0.0.1:7341/health
```

Stop any manually started or Python daemon on port 7341 first, or the new one exits on bind failure and launchd keeps retrying.

## Update the binary

```sh
launchctl kickstart -k gui/$(id -u)/com.intentocracy.daemon
```

## Uninstall

```sh
launchctl bootout gui/$(id -u)/com.intentocracy.daemon
rm ~/Library/LaunchAgents/com.intentocracy.daemon.plist
```

Data (`~/.intentocracy/`, including the DB and token) is left in place; delete it yourself if you want it gone. Logs: `~/.intentocracy/logs/daemon.{out,err}.log`.
