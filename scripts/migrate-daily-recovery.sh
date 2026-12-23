#!/bin/sh
# Switch an already configured daily job to the signed native entry point.
set -eu
umask 077
root="$HOME/.MemoryPilot/config/daily-recovery"
bin="$HOME/.local/bin/MemoryPilot"
label=com.soflution.memorypilot-daily-recovery
job="$HOME/Library/LaunchAgents/$label.plist"
domain="gui/$(id -u)"
test -f "$root/reference.json" && test -f "$job" || exit 1
codesign --verify --strict -R='anchor apple generic and identifier "MemoryPilot" and certificate leaf[subject.OU] = "TB8CC687M3"' "$bin"
test "$(plutil -extract Label raw "$job")" = "$label"
launchctl print "$domain/$label" | grep -q 'state = not running' || exit 1
backup=$(mktemp "$root/launch-agent.XXXXXXXX")
cp -p "$job" "$backup"
next=$(mktemp "$root/native.XXXXXXXX")
cp -p "$job" "$next"
plutil -replace ProgramArguments -json '[]' "$next"
plutil -insert ProgramArguments.0 -string "$bin" "$next"
plutil -insert ProgramArguments.1 -json '"--daily-recovery"' "$next"
# Every hour from 10:00 to 23:00: a day already saved ends at once, and a day
# missed at 10:00 because the vault was locked is saved at the next hour.
plutil -replace StartCalendarInterval -json '[]' "$next"
for hour in 10 11 12 13 14 15 16 17 18 19 20 21 22 23; do
    plutil -insert StartCalendarInterval -json "{\"Hour\":$hour,\"Minute\":0}" -append "$next"
done
plutil -lint "$next"
launchctl bootout "$domain/$label"
if ! mv "$next" "$job" || ! launchctl bootstrap "$domain" "$job"; then
    cp -p "$backup" "$job"
    launchctl bootstrap "$domain" "$job"
    exit 1
fi
