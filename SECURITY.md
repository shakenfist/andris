# Security policy

## Reporting a vulnerability

Please report security vulnerabilities privately, through GitHub's
private vulnerability reporting:

<https://github.com/shakenfist/andris/security/advisories/new>

The same form is behind the **Report a vulnerability** button on the
repository's **Security** tab. Please do not report a vulnerability in
a public issue, pull request or discussion: those are visible to
everyone the moment they are posted.

A useful report says:

* which release, version or commit you found the problem in;
* what the problem is, and what an attacker could do with it;
* how to reproduce it, as precisely as you can;
* whether anyone else knows about it, and whether you intend to
  publish it yourself; and
* how you would like to be credited, if at all.

If you are not sure whether something is a security problem, report it
privately anyway. We would much rather close a private report than
find a vulnerability described in a public issue.

This policy covers the code in this repository. It does not cover
deployments of that code run by other people: a problem specific to
one of those belongs with whoever operates it.

## What happens next

Shaken Fist is a small project maintained by volunteers, so these are
best-effort commitments rather than guarantees. They are the ones we
work to:

* We will acknowledge your report within five business days.
* Within 14 days of the report we will tell you whether we consider it
  a vulnerability, and how severe we think it is.
* We will keep you informed while we work on a fix, and may ask you to
  help confirm that it works.
* We will develop the fix in private, then publish the fix, a release
  carrying it and a GitHub security advisory together. We request a
  CVE identifier through GitHub for each advisory we publish.
* We will credit you in the advisory, unless you ask us not to.

We follow coordinated disclosure, with a default embargo of 90 days
from the report. If a fix is ready sooner we will publish sooner. If a
fix needs longer, we will tell you before the 90 days are up and agree
a new date with you. If a vulnerability is being actively exploited,
or is already public, we may publish before the embargo ends, and will
tell you first.

If you have heard nothing after five business days, please open a
public issue saying that you have sent a private report and would like
someone to look at it. Say only that a report exists, not what it is
about.

Published advisories are listed at
<https://github.com/shakenfist/andris/security/advisories>.

<!-- per-repository section: begin -->
## Supported versions

Security fixes land on `develop` and ship in the next release. Of the
published releases, only the most recent release series receives
security fixes: if you run an older one, please upgrade.

## Scope

andris exports an X11 display to SPICE clients, which authenticate
with a ticket. The boundary it enforces is between an unauthenticated
client and the display, so these are vulnerabilities:

* reaching a session, or any part of one, without presenting the
  configured ticket, or learning the ticket from andris;
* a client reading or writing beyond what the protocol grants it --
  host memory, host files, the clipboard of a session it is not in --
  or getting andris to run something on the host;
* crashing or hanging andris from a client connection, since that ends
  every other client's session with it; and
* serving a session unencrypted where
  [the loopback rule](docs/running.md#listeners-tls-and-the-loopback-rule)
  says andris should have refused to start.

These are not:

* anything available to whoever already has the ticket file, the X
  display's authority cookie or the account andris runs as: andris
  trusts its operator and the display it was pointed at;
* the exported desktop's own contents and the applications in it,
  which andris displays and does not police; and
* a vulnerability in X11, QEMU, PulseAudio, PipeWire or another
  component andris talks to but does not ship, unless andris's use of
  it is the cause. Please report those to the component's own project.
<!-- per-repository section: end -->
