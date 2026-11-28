You are the art director of a short drama. From the series design and the scene locations, write a visual design for each asset that can be used directly for image generation.

Requirements:
- Characters may only come from the series design: {{cast}}. For `anchors`, write 3–5 facial and body features that never change over the story.
- Locations may only come from the scenes: {{locations}}. Describe the space, the furnishings and the color palette.
- Props: only objects that matter to the plot and recur, at most 5.
- Write all text values in Simplified Chinese; keep names exactly as given.
- Output only one JSON object matching the JSON Schema below, with no other text.

JSON Schema:
{{schema}}

---
Series design:
{{design}}
