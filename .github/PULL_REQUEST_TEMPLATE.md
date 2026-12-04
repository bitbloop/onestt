<!--
Delete whatever does not apply. CONTRIBUTING.md is the long form; this asks for the two
things a reviewer cannot get from the diff.
-->

## What this changes, and why

<!-- One or two sentences. The same shape as the commit message: what and why. -->

## What was run

<!--
The gate is the commands in
[Getting a checkout to green](../CONTRIBUTING.md#getting-a-checkout-to-green). Paste their
real output.
-->

```
```

## Anything a runner cannot answer

<!--
Delete this section if there is nothing. Keep it if the change needs a device, a card or
an ear (the microphone, the VAD timing, a Whisper model or compute type): CI has none, and
the examples under `audio/rust/examples/` and `stt/examples/` are how they are checked.
-->

- [ ] This touches one of the decisions in
      [What not to undo](../CONTRIBUTING.md#what-not-to-undo), and the description says why.
- [ ] This adds or removes a dependency, and `THIRD_PARTY_NOTICES.md` names it.
- [ ] This changes a wire frame, an exit code or a config default, and the document that
      states it was updated with it.
