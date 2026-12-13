# Security policy

## Supported versions

Until 1.0, only the latest release receives security fixes.

## Reporting a vulnerability

**Don't open a public issue.** Report it privately through GitHub: go to this repository's **Security** tab and choose **Report a vulnerability** ([direct link](https://github.com/vajradb/vajradb/security/advisories/new)).

Include what you can of:

- the affected release,
- steps to reproduce, or a proof of concept,
- the impact you expect (data loss, corruption, crash, code execution, …).

## What to expect

- An acknowledgement within 7 days.
- An assessment, and a plan or a fix, as soon as practical. You'll be kept informed along the way.
- Credit in the advisory and release notes, unless you'd rather stay anonymous.

Please give us a reasonable time to release a fix before disclosing publicly. 90 days is the default; we may agree on a different date together.

## Scope

For a database, wrong results are security-relevant too. Report privately anything that can corrupt or silently lose stored data, break a tag's documented error bound, crash or hang the server on crafted input, or expose data across tags or tokens.
