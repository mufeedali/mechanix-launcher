#!/bin/sh
# The PIN helper's user and state directory, then the helper setuid to
# that user. Until this runs the helper refuses (NotSetUp) and the PIN is
# unavailable, which is safe. chown clears the setuid bit, so chmod comes
# after it; 04555 leaves the binary read-only to its owner too.
set -e
systemd-sysusers mechanix-pin.conf
systemd-tmpfiles --create mechanix-pin.conf
chown mechanix-pin:root /usr/libexec/mechanix-pin-helper
chmod 04555 /usr/libexec/mechanix-pin-helper
