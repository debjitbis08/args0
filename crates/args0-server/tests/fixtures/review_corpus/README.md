# Review fixture corpus (P1)

Each `cases/<id>.json` holds a task, a pre-change tree (`before`) and changed
files (`after`, `null` deletes). Clean controls have no expected defects.

The adjudicated answer key lives in `../review_corpus_answers.json`, outside
this root, so it is never indexed or placed in a reviewer packet. Tests assert
that no defect ID or note reaches any packet.

Paired evaluation counts confirmed unique defects, false positives, joint
misses and marginal discoveries from adjudicated labels or explicit human
dispositions only — never from path mentions.
