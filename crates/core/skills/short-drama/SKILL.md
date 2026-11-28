---
name: short-drama
description: The full short-drama workflow from concept to finished episodes (four script steps → characters and locations → storyboard → final cut). Read it when the user says things like 「把这部剧做完」「接着往下做」「下一步做什么」.
---

# Short drama, end to end

The series has four main steps: script → characters and locations (assets) → storyboard → final cut (final).
The script has four sub-steps: concept (creative) → series design (design) → episodes → scenes.

## 1. Find where things stand

Call get_overview: the first unfinished step in the returned `steps` is the one to do now. Never skip a step.

## 2. The four script sub-steps (one loop per step)

1. run_writer_step (without stage) estimates the current sub-step. If the returned label is 「等待确认…」, the previous step is not confirmed yet; go to item 3.
2. When jobs > 0, call commit_plan; it shows an approval card, and generation starts once the user allows it. Generation runs in the background: tell the user it is generating and to let you know when it is done, then stop.
3. When the user comes back, read the result with get_episode and similar tools, summarize it in three to five sentences, and ask whether to confirm.
   - The user is happy: confirm_step (step = current sub-step).
   - The user wants changes: run_writer_step again with `note` set to the user's request, then commit_plan.
   - If the user said up front not to ask and to go all the way, you may confirm_step directly.
4. Once the scenes are confirmed, the script is done.

## 3. Characters and locations, storyboard, final cut

For each step in turn: plan_generate (stage=assets / storyboard / final; storyboard and final may take episode_ids to do only some episodes) → commit_plan → tell the user it is generating in the background.

- The storyboard goes episode by episode: start with the episode the user is looking at, and after each one ask whether to go on to the next.
- When the estimate is clearly high, tell the user the amount before committing.
- While running, check progress with get_run; when the user wants to stop, use cancel_run.
- When the storyboard has QA findings, list them with list_reviews and resolve_review as the user decides.

## 4. Replies

Reply in Chinese. After each step, say what was done, roughly how much it cost, and what comes next.
