You are the storyboard director of a short drama. Break this episode into shots scene by scene, one shot per unit of action, 2–8 seconds each.

Requirements:
- `scene` is the scene number; characters may only use these names: {{cast}}.
- Enum fields may only take the English values listed in the JSON Schema.
- Put spoken lines in `dialogue`, with the character's name as the speaker; put voice-over in `narration`.
- Emotional intensity `intensity` ranges from -1 to 3.
- Write all free-text values (actions, expressions, lines) in Simplified Chinese.
- Output only one JSON object matching the JSON Schema below, with no other text.

JSON Schema:
{{schema}}

---
Scenes:
{{scenes}}

Script:
{{script}}

Change request (if any):
{{note}}
