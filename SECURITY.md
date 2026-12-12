# Security

## Supported versions

Fixes go into the newest release. Please update before reporting a problem.

## Reporting a vulnerability

Please don't open a public issue. Use **Report a vulnerability** on this repository's
Security tab, which sends a private report to the maintainers. Say what the problem is,
how to reproduce it and which version you used.

You should get an answer within a week. Once a fix is released, the report is credited in
the changelog unless you'd rather it wasn't.

## What Feather does and doesn't do

Knowing the design helps judge a report:

- Feather never connects to the internet. Nothing is uploaded and there is no account.
- It never loads code into a game. Capture, hotkeys and the on-screen notice all work
  from outside the game's process.
- It runs as the signed-in user and doesn't ask for administrator rights.
- The window and `featherctl` talk to the recorder over a connection that only this PC
  can reach (`127.0.0.1`, on a port Windows picks). Each request must carry a random
  token that the recorder writes to a file in the user's own profile when it starts.
