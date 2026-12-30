# Resume the heavy queue at login

Adding a job, or running `heavy --list` while unfinished jobs exist, starts the runner when it is not running; after a reboot that also resumes the job that was running when the machine went down. If you want queued jobs to resume on their own without typing anything, start the runner at login. Only one runner ever runs: extra starts exit at once. A runner with nothing to do leaves after 30 minutes (`HEAVY_IDLE_EXIT_SEC`).

## Windows (Task Scheduler)

```powershell
$exe = (Get-Command heavy).Source
schtasks /Create /TN "heavy runner" /SC ONLOGON /TR "`"$exe`" --runner" /F
```

## Linux (systemd user unit)

`~/.config/systemd/user/heavy.service`:

```ini
[Unit]
Description=heavy job queue runner

[Service]
ExecStart=%h/.cargo/bin/heavy --runner
Restart=on-failure

[Install]
WantedBy=default.target
```

```sh
systemctl --user enable --now heavy.service
```

Jobs started by this runner get the environment saved when they were queued, so your shell's PATH still applies.

## macOS (launchd)

`~/Library/LaunchAgents/dev.lowram.heavy.plist`:

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>dev.lowram.heavy</string>
  <key>ProgramArguments</key>
  <array><string>/Users/YOU/.cargo/bin/heavy</string><string>--runner</string></array>
  <key>RunAtLoad</key><true/>
</dict>
</plist>
```

```sh
launchctl load ~/Library/LaunchAgents/dev.lowram.heavy.plist
```
