# Known limitations

- Cloud inference is a language model call, not internet research.
- Model answers can be factually wrong.
- German only. Intent recognition uses word rules and does not cover every phrasing; unclear hardware questions lead to a follow-up question, and some paraphrases are still treated as conversation.
- Gaming mode is not released.
- Desktop perception (RTDI) is disabled by default and experimental.
- Persistent memory is not production ready and not part of this repository.
- The GPU memory reserve has not been measured continuously during personal voice use; admission checks before loading cannot prevent later use by other programs.
- A single conversation recovery failure was observed after a declined gaming command. The cause is open.
- The privacy filter before cloud requests uses word rules and does not recognise every personal phrasing.
- The maintainer's personal acceptance of the signed build is a functional check on one machine, not an unrestricted production approval.
- A request submitted while a crashed bridge manager is still shutting down can be lost. It is not
  executed; sending it again starts a new child process.
- Some voice-engine tests assert real-time audio latency and can fail on a loaded machine. CI runs them
  optimised and serially.
