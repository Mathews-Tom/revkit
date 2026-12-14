# Revkit’s north star

**Make a useful second review of committed changes as easy as running `revkit review`.** Developers use the coding harness and account they already have. They get findings they can act on, a clear record of what was and was not reviewed, and a receipt they can verify without the reviewer.

## The workflow to protect

A developer installs Revkit, trusts the checkout once, previews the exact committed comparison, and starts a fresh reviewer session before opening or updating a PR. They can change the reviewer profile without changing the comparison, the context they chose to share, or how they read the result. Harness parity means the same workflow and honest result semantics, not identical tools, telemetry, or findings from every provider.

- **Useful findings.** Anchor claims to real committed lines. Judge quality by confirmed material defects found, material defects missed, and false positives on ordinary work—not by finding count or a clean exit alone.
- **Honest completion.** Show settled and unsettled paths. A failed, refused, or partial review is never clean. Verify a receipt against independently selected inputs; verification does not prove that the reviewer was right or authenticate who ran it.
- **User control.** Send source only to the chosen, authorized harness. Make diff and repository context explicit. The harness owns sign-in, billing, and model access; Revkit does not silently switch accounts or providers.

## What Revkit is not

Revkit is not a hosted reviewer, credential store, CI service, general-purpose sandbox, or tool that fixes or merges changes. A fresh reviewer session separates the review from the author’s conversation; it does not require a fresh machine or imply filesystem or network confinement. Adapter restrictions and post-run audits are different controls. A managed worker can enforce a specific pre-dispatch policy for operators who need it; ordinary review does not require one.

Platform checks establish whether the distribution works where we claim it does. Install the exact source package on supported targets and exercise any shipped binary against its advertised runtime requirements. Start with fresh native CI or an isolated install root that can test the failure in question. Use a separate VM when it covers a specific gap those checks cannot. Do not make unsupported platforms release gates. The [release procedure](releasing.md) owns the current requirements; this document does not waive them.

## How to decide what to work on next

1. **Name the user problem.** Identify where a developer cannot complete a first review, misses a consequential defect, cannot trust the stated coverage, or cannot verify the result. Use an observed failure or a concrete acceptance case for a support promise.
2. **Fix the smallest responsible boundary.** Prefer changes that improve the shared workflow. Add harness-specific controls only where that harness or an explicit policy needs them. Add a check or environment only if it can catch a named failure that the existing checks cannot.
3. **Measure the outcome.** Track unassisted completion, time to a useful result, and settled coverage on real changes. Compare confirmed findings and misses before claiming that Revkit can replace an existing reviewer. Synthetic tests establish mechanics, not review quality.

If a proposal improves none of these outcomes and is not needed to keep an existing promise, defer it. The roadmap sequences this work; it does not redefine the product.
