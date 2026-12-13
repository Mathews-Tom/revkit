# Revkit: How a Review Works {#revkit-overview}

Revkit reviews a pinned Git comparison with a fresh reviewer session. It checks every finding location against committed source and reports which paths settled.[](source:review-entry)[](source:anchors)[](source:coverage)

- `plan` previews the scope without starting a reviewer.[](source:planning)
- A live review can send source to the model provider behind the selected harness.[](source:dispatch)
- A plausible finding is not a verified defect. A review that stops early can retain anchored findings without settling the whole comparison.[](source:anchors)[](source:settlement)
- Offline receipt verification checks consistency with the intended inputs, not who ran the review.[](source:binding)[](source:unsigned)

@answer scope="Committed source snapshot · not a release or runtime qualification"
@meta locale=en style=editorial repo_url=https://github.com/Mathews-Tom/revkit repo_revision=6df41d7704344cb1c1a2b5705c81df49bd3f0807
@source comparison title="Choose the local default branch and pin the merge base" path=src/snapshot.rs lines=223:269
@source planning title="Build and print a plan without starting a reviewer" path=src/main.rs lines=706:733
@source trust title="Register the checkout and profile outside the repository" path=src/runtime.rs lines=386:415
@source routes title="Live adapter IDs" path=src/runtime.rs lines=89:94
@source review-entry title="Enforce trust and select context and check mode" path=src/main.rs lines=844:895
@source saved-run title="Pin the comparison, run the review and save its report" path=src/main.rs lines=896:959
@source dispatch title="Dispatch one request per admitted unit" path=src/review.rs lines=530:579
@source anchors title="Resolve anchor IDs against pinned Git blobs" path=src/review.rs lines=868:945
@source settlement title="Keep findings, stop dispatch and decide review status" path=src/review.rs lines=625:669
@source coverage title="Report settled coverage and unsettled reasons" path=src/main.rs lines=1799:1816
@source import title="Validate an offline export without authenticating or launching a reviewer" path=src/native_result.rs lines=141:179
@source binding title="Compare receipt evidence with independently selected inputs" path=src/receipt.rs lines=584:635
@source unsigned title="Require valid coverage and check evidence; mark the receipt unsigned" path=src/receipt.rs lines=716:772

## From Commits to Findings {#review-flow}

@workflow id=review-path title="The Committed Review Path"
| role frontend | Local input |
| role backend | Revkit |
| role external | Selected harness |
| role database | Local evidence |
| pin | Pin commits | frontend | source:comparison |
| plan | Plan scope | backend | source:planning |
| run | Start reviewer | external | source:dispatch |
| save | Save findings and coverage | database | source:saved-run |
| pin > plan | |
| plan > run | if admitted |
| run > save | review evidence | emphasis |

@steps id=review-steps
| pin-step | Pin commits | Unless you name a base or commit, Revkit compares committed `HEAD` to its merge base with the locally known remote default branch. Uncommitted changes are not inputs.[](source:comparison)[](source:saved-run) | review-path | pin |
| plan-step | Plan scope | Run `revkit plan` to see selected paths and what fits in the review requests. A plan is not evidence that any path was reviewed.[](source:planning) | review-path | plan |
| run-step | Start reviewer | Revkit requires a trusted checkout. It starts a fresh session for each admitted unit and stops dispatching when a unit does not complete. Project checks are opt-in.[](source:trust)[](source:review-entry)[](source:dispatch)[](source:settlement) | review-path | run |
| save-step | Save findings and coverage | Revkit matches returned anchor IDs to Git blobs. Missing coverage stays visible in the report, even when some anchored findings are valid.[](source:anchors)[](source:coverage) | review-path | save |

## Which Route Sends Source? {#review-routes}

| Route | What Revkit does |
| --- | --- |
| OMP live | Launches OMP. The default is diff context; repository context is opt-in.[](source:routes)[](source:review-entry) |
| Claude Code live | Launches Claude Code with a selected profile. The default is repository context.[](source:routes)[](source:review-entry) |
| `inspect-result` | Reads an existing export from Claude Code, Codex, or Antigravity. Checks the export against a pinned plan without starting a harness or changing a saved review. Codex and Antigravity are import-only.[](source:routes)[](source:import) |

@callout level=warning title="A Live Review Can Disclose Source"
| Only review what the selected harness and model provider are allowed to receive. Revkit is not a sandbox. OMP repository-context tools are not confined to the exported tree; Revkit marks a detected boundary crossing incomplete after the fact.[](source:review-entry)[](source:dispatch) |

## What Can You Conclude From the Output? {#review-evidence}

| Artifact | What it shows |
| --- | --- |
| Anchored finding | A reviewer pointed to a location that resolves in the pinned source. Read the code and decide whether the finding is correct.[](source:anchors) |
| Path coverage | The number of selected paths whose verdicts passed validation. An incomplete review is not clean, even if it has no findings.[](source:settlement)[](source:coverage) |
| Portable receipt | Offline `verify` matches the recorded review to independently chosen committed inputs, including required check evidence. An unsigned receipt does not prove that the claimed execution occurred.[](source:binding)[](source:unsigned) |

## What Should You Check Before Acting? {#review-checklist}

- [ ] Check the base, head, selected paths and reviewer route with `revkit plan`.
- [ ] Confirm that your selected harness and provider may receive the review inputs.
- [ ] Read the findings in context and check which paths are still unsettled.
- [ ] If someone shares a receipt, verify it against inputs you select independently.

The [user guide](https://github.com/Mathews-Tom/revkit/blob/main/docs/user-guide.md) gives commands, setup options and the trust boundaries for each route.
