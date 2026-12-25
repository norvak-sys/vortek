# Security policy

## Reporting a vulnerability

Report suspected vulnerabilities privately through GitHub: open the repository's **Security** tab and choose **Report a vulnerability**. Do not put details, logs, keys or personal data into public issues. If private reporting is not shown, open a short issue that only asks for a private channel.

## Status of this code

This is a source preview. It has had internal reviews of specific areas, not a complete security audit. There is no guaranteed response time.

- Keep every service on the loopback interface.
- The older online route is not part of this repository. Enabling `allow_fcc` stops the gateway at start-up, and requests asking for it are refused.
- Cloud requests are filtered by word rules that do not recognise every personal phrasing. Grant cloud consent only for text you are willing to send.
- Create your own publisher and reviewer keys. The key material under `tests/fixtures/` is public test data; the release tooling rejects it, and you must never trust it.
- Never commit API keys, trust stores, recordings, transcripts or telemetry exports.
