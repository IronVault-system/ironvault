# Start the IronVault graphical recovery console automatically on tty1.
# Serial consoles (ttyS0) and other VTs keep a normal text login shell.
if [ -z "${DISPLAY:-}" ] && [ "$(tty 2>/dev/null || true)" = "/dev/tty1" ] \
   && [ -x /usr/local/bin/ironvault-gui-session ]; then
    /usr/local/bin/ironvault-gui-session
fi
