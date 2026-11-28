//! Pipeline editor: one template as a node graph on a canvas.
//! Drag the background to pan, the wheel to zoom, a node's title to move it; click an output port
//! then an input port to wire them, click a wired input to cut it. Every change is validated;
//! saving writes the next version, which makes stale only the shots that use this template.
//
// shortcut: no dry run or minimap; nodes and text do not scale with zoom (positions do).

use std::collections::BTreeMap;
use std::sync::Arc;

use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, FocusableExt as _, Selectable as _, Sizable as _,
    StyledExt as _, WindowExt as _,
    button::{Button, ButtonGroup, ButtonVariants as _},
    h_flex,
    input::{Input, InputState},
    menu::{DropdownMenu as _, PopupMenuItem},
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use serde_json::json;
use studio_core::Studio;
use studio_core::compiler::vocab;
use studio_core::pipeline::{NODE_TYPES, Node, Pipeline, node_type};

const NODE_W: f32 = 190.;
const HEAD_H: f32 = 30.;
const ROW_H: f32 = 26.;
const CLASSES: &[&str] = &["dialogue", "action", "camera", "vfx", "establishing"];

fn kind_label(kind: &str) -> std::borrow::Cow<'static, str> {
    match kind {
        "keyframe" | "video" | "tts" | "qa_gate" | "motion" => t!(format!("node.{kind}")),
        _ => t!("node.node"),
    }
}

enum Drag {
    Pan {
        from: Point<Pixels>,
        start: Point<Pixels>,
    },
    Node {
        id: String,
        from: Point<Pixels>,
        start: (f32, f32),
    },
}

pub struct PipelineEditor {
    studio: Arc<Studio>,
    pub(crate) templates: Vec<Pipeline>,
    pub(crate) draft: Pipeline,
    /// Canvas positions, saved in the template's `ui.positions`.
    positions: BTreeMap<String, (f32, f32)>,
    offset: Point<Pixels>,
    zoom: f32,
    drag: Option<Drag>,
    /// Output port picked first when wiring: (node, output).
    wiring: Option<(String, String)>,
    pub(crate) error: Option<String>,
    key: Entity<InputState>,
}

impl PipelineEditor {
    pub fn new(studio: Arc<Studio>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let key =
            cx.new(|cx| InputState::new(window, cx).placeholder(t!("pipeline.key_placeholder")));
        let mut this = Self {
            studio,
            templates: vec![],
            draft: Pipeline {
                key: String::new(),
                version: 0,
                applies_to: Default::default(),
                nodes: Default::default(),
                ui: serde_json::Value::Null,
            },
            positions: BTreeMap::new(),
            offset: point(px(40.), px(40.)),
            zoom: 1.0,
            drag: None,
            wiring: None,
            error: None,
            key,
        };
        this.reload();
        if let Some(first) = this.templates.first().cloned() {
            this.open(first);
        }
        this
    }

    pub fn reload(&mut self) {
        self.templates = self.studio.pipelines().unwrap_or_default();
    }

    pub(crate) fn open(&mut self, p: Pipeline) {
        // Saved layout, else columns by dependency depth.
        let order = p
            .validate()
            .unwrap_or_else(|_| p.nodes.keys().cloned().collect());
        let mut depth: BTreeMap<String, usize> = BTreeMap::new();
        for id in &order {
            let d = p
                .upstream(id)
                .iter()
                .filter_map(|u| depth.get(*u))
                .max()
                .map_or(0, |d| d + 1);
            depth.insert(id.clone(), d);
        }
        let mut rows: BTreeMap<usize, f32> = BTreeMap::new();
        self.positions = order
            .iter()
            .map(|id| {
                let saved = p.ui["positions"][id]
                    .as_array()
                    .and_then(|a| Some((a.first()?.as_f64()? as f32, a.get(1)?.as_f64()? as f32)));
                let pos = saved.unwrap_or_else(|| {
                    let col = depth[id];
                    let row = rows.entry(col).or_insert(0.);
                    let pos = (col as f32 * (NODE_W + 48.), *row);
                    *row += 140.;
                    pos
                });
                (id.clone(), pos)
            })
            .collect();
        self.draft = p;
        self.wiring = None;
        self.revalidate();
    }

    fn revalidate(&mut self) {
        self.error = self.draft.validate().err().map(|e| format!("{e:#}"));
    }

    fn changed(&mut self, cx: &mut Context<Self>) {
        self.revalidate();
        cx.notify();
    }

    fn add_node(&mut self, kind: &str, cx: &mut Context<Self>) {
        let id = (1..)
            .map(|n| format!("{kind}{n}"))
            .find(|id| !self.draft.nodes.contains_key(id))
            .unwrap_or_default();
        let x = self.positions.values().map(|p| p.0).fold(0., f32::max) + NODE_W + 80.;
        self.positions.insert(id.clone(), (x, 0.));
        self.draft.nodes.insert(
            id,
            Node {
                kind: kind.into(),
                params: serde_json::Value::Null,
                inputs: Default::default(),
            },
        );
        self.changed(cx);
    }

    fn remove_node(&mut self, id: &str, cx: &mut Context<Self>) {
        self.draft.nodes.remove(id);
        self.positions.remove(id);
        for n in self.draft.nodes.values_mut() {
            n.inputs.retain(|_, (src, _)| src != id);
        }
        self.changed(cx);
    }

    /// Output port clicked: remember it. Input port clicked: wire it, or cut its wire.
    pub(crate) fn port(&mut self, node: &str, port: &str, output: bool, cx: &mut Context<Self>) {
        if output {
            self.wiring = Some((node.into(), port.into()));
        } else if let Some((src, out)) = self.wiring.take() {
            if src != node
                && let Some(n) = self.draft.nodes.get_mut(node)
            {
                n.inputs.insert(port.into(), (src, out));
            }
        } else if let Some(n) = self.draft.nodes.get_mut(node) {
            n.inputs.remove(port);
        }
        self.changed(cx);
    }

    pub(crate) fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let typed = self.key.read(cx).value().trim().to_string();
        let mut p = self.draft.clone();
        if !typed.is_empty() {
            p.key = typed;
        }
        p.ui = json!({ "positions": self.positions.iter().map(|(k, (x, y))| (k.clone(), json!([x, y]))).collect::<serde_json::Map<_, _>>() });
        match self.studio.save_pipeline(p.clone()) {
            Ok(v) => {
                window.push_notification(t!("pipeline.saved", key = p.key, v = v), cx);
                p.version = v;
                self.reload();
                self.open(p);
            }
            Err(e) => window.push_notification(format!("{e:#}"), cx),
        }
        cx.notify();
    }

    /// Port centre in canvas coordinates.
    fn port_at(&self, node: &str, index: usize, output: bool) -> Point<Pixels> {
        let (x, y) = self.positions.get(node).copied().unwrap_or_default();
        let x = x * self.zoom + if output { NODE_W } else { 0. };
        point(
            self.offset.x + px(x),
            self.offset.y + px(y * self.zoom + HEAD_H + ROW_H * index as f32 + ROW_H / 2.),
        )
    }

    fn render_node(&self, id: &str, node: &Node, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let t = node_type(&node.kind);
        let (x, y) = self.positions.get(id).copied().unwrap_or_default();
        let inputs = t.map_or(&[][..], |t| t.inputs);
        let outputs = t.map_or(&[][..], |t| t.outputs);
        let rows = inputs.len().max(outputs.len()).max(1);
        let id_owned = id.to_string();
        let picked = self.wiring.as_ref().is_some_and(|(n, _)| n == id);
        let port = |label: String, wired: bool, port_id: ElementId| {
            h_flex()
                .id(port_id)
                .h(px(ROW_H))
                .gap_1()
                .items_center()
                .cursor_pointer()
                .child(
                    div()
                        .size(px(10.))
                        .rounded_full()
                        .border_1()
                        .border_color(theme.primary)
                        .when(wired, |el| el.bg(theme.primary)),
                )
                .child(div().text_xs().child(label))
        };
        let mut body = h_flex().justify_between().px_2();
        let mut left = v_flex();
        for (name, ty) in inputs {
            let wired = node.inputs.contains_key(*name);
            let (n, p) = (id_owned.clone(), name.to_string());
            left = left.child(
                port(
                    format!("{name}:{ty}"),
                    wired,
                    ElementId::Name(format!("in-{id}-{name}").into()),
                )
                .on_click(cx.listener(move |this, _, _, cx| this.port(&n, &p, false, cx)))
                .test_support(),
            );
        }
        let mut right = v_flex().items_end();
        for (name, ty) in outputs {
            let (n, p) = (id_owned.clone(), name.to_string());
            right = right.child(
                port(
                    format!("{ty}:{name}"),
                    picked,
                    ElementId::Name(format!("out-{id}-{name}").into()),
                )
                .flex_row_reverse()
                .on_click(cx.listener(move |this, _, _, cx| this.port(&n, &p, true, cx)))
                .test_support(),
            );
        }
        body = body.child(left).child(right);
        // Video picks a model ("auto" = routing decides).
        let model = (node.kind == "video").then(|| {
            let current = node.params["model"].as_str().unwrap_or("auto").to_string();
            let mut models: Vec<String> = vec!["auto".into()];
            models.extend(
                self.studio
                    .models()
                    .into_iter()
                    .filter(|m| m.capability == "video")
                    .map(|m| m.id),
            );
            let this = cx.entity().downgrade();
            let n = id_owned.clone();
            Button::new(ElementId::Name(format!("model-{id}").into()))
                .xsmall()
                .outline()
                .label(t!("pipeline.model", model = current))
                .dropdown_menu(move |mut menu, _, _| {
                    for m in &models {
                        let (this, n, m) = (this.clone(), n.clone(), m.clone());
                        menu = menu.item(
                            PopupMenuItem::new(m.clone())
                                .checked(m == current)
                                .on_click(move |_, _, cx| {
                                    let _ = this.update(cx, |p, cx| {
                                        if let Some(node) = p.draft.nodes.get_mut(&n) {
                                            node.params = if m == "auto" {
                                                serde_json::Value::Null
                                            } else {
                                                json!({ "model": m })
                                            };
                                        }
                                        p.changed(cx);
                                    });
                                }),
                        );
                    }
                    menu
                })
        });
        let n_drag = id_owned.clone();
        let n_remove = id_owned.clone();
        v_flex()
            .absolute()
            // Clicks on a node are for the node, not for panning (which would also drop a pending wire).
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .left(self.offset.x + px(x * self.zoom))
            .top(self.offset.y + px(y * self.zoom))
            .w(px(NODE_W))
            .min_h(px(HEAD_H + ROW_H * rows as f32))
            .pb_1()
            .rounded(theme.radius)
            .border_1()
            .border_color(if picked { theme.primary } else { theme.border })
            .bg(theme.background)
            .child(
                h_flex()
                    .id(ElementId::Name(format!("node-{id}").into()))
                    .h(px(HEAD_H))
                    .px_2()
                    .justify_between()
                    .items_center()
                    .bg(theme.secondary)
                    .cursor_move()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            let start = this.positions.get(&n_drag).copied().unwrap_or_default();
                            this.drag = Some(Drag::Node {
                                id: n_drag.clone(),
                                from: e.position,
                                start,
                            });
                        }),
                    )
                    .child(
                        div()
                            .text_sm()
                            .font_semibold()
                            .child(format!("{} · {id}", kind_label(&node.kind))),
                    )
                    .child(
                        Button::new(ElementId::Name(format!("remove-{id}").into()))
                            .ghost()
                            .xsmall()
                            .label("✕")
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.remove_node(&n_remove, cx)),
                            ),
                    ),
            )
            .child(body)
            .children(model.map(|m| div().px_2().child(m)))
    }
}

impl Render for PipelineEditor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let _ = window;
        let theme = cx.theme().clone();
        let muted = theme.muted_foreground;
        let current_key = self.draft.key.clone();

        // Wires, in canvas-local coordinates.
        let mut wires = vec![];
        for (id, node) in &self.draft.nodes {
            let Some(t) = node_type(&node.kind) else {
                continue;
            };
            for (i, (name, _)) in t.inputs.iter().enumerate() {
                let Some((src, out)) = node.inputs.get(*name) else {
                    continue;
                };
                let Some(st) = self.draft.nodes.get(src).and_then(|n| node_type(&n.kind)) else {
                    continue;
                };
                let j = st.outputs.iter().position(|(o, _)| o == out).unwrap_or(0);
                wires.push((self.port_at(src, j, true), self.port_at(id, i, false)));
            }
        }
        let color = theme.primary;
        let edges = canvas(
            |_, _, _| (),
            move |bounds, _, window, _| {
                for (a, b) in wires {
                    let (a, b) = (a + bounds.origin, b + bounds.origin);
                    let dx = ((b.x - a.x).abs() / 2.).max(px(40.));
                    let mut path = PathBuilder::stroke(px(2.));
                    path.move_to(a);
                    path.cubic_bezier_to(b, point(a.x + dx, a.y), point(b.x - dx, b.y));
                    if let Ok(p) = path.build() {
                        window.paint_path(p, color);
                    }
                }
            },
        )
        .absolute()
        .size_full();

        let nodes: Vec<AnyElement> = self
            .draft
            .nodes
            .clone()
            .iter()
            .map(|(id, n)| self.render_node(id, n, cx).into_any_element())
            .collect();

        let board = div()
            .id("pipeline-canvas")
            .relative()
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .border_1()
            .border_color(theme.border)
            .rounded(theme.radius)
            .bg(theme.secondary.opacity(0.3))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, e: &MouseDownEvent, _, _| {
                    this.wiring = None;
                    this.drag = Some(Drag::Pan {
                        from: e.position,
                        start: this.offset,
                    });
                }),
            )
            .on_mouse_move(cx.listener(|this, e: &MouseMoveEvent, _, cx| {
                match &this.drag {
                    Some(Drag::Pan { from, start }) => this.offset = *start + (e.position - *from),
                    Some(Drag::Node { id, from, start }) => {
                        let d = e.position - *from;
                        let pos = (
                            start.0 + f32::from(d.x) / this.zoom,
                            start.1 + f32::from(d.y) / this.zoom,
                        );
                        this.positions.insert(id.clone(), pos);
                    }
                    None => return,
                }
                cx.notify();
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.drag = None),
            )
            .on_scroll(cx.listener(|this, e: &ScrollEvent, _, cx| {
                let dy = f32::from(e.delta.pixel_delta(px(16.)).y);
                this.zoom = (this.zoom * (1.0 + dy / 400.)).clamp(0.5, 1.8);
                cx.notify();
            }))
            .child(edges)
            .children(nodes);

        let picked_classes = self.draft.applies_to.class.clone();
        v_flex()
            .size_full()
            .p_4()
            .gap_3()
            .child(
                h_flex()
                    .gap_3()
                    .items_center()
                    .child(
                        div()
                            .text_sm()
                            .text_color(muted)
                            .child(t!("pipeline.template")),
                    )
                    .child(
                        ButtonGroup::new("pipeline-list")
                            .outline()
                            .small()
                            .children(self.templates.iter().map(|p| {
                                Button::new(ElementId::Name(format!("tpl-{}", p.key).into()))
                                    .label(format!("{} v{}", p.key, p.version))
                                    .selected(p.key == current_key)
                            }))
                            .on_click(cx.listener(|this, clicked: &Vec<usize>, _, cx| {
                                if let Some(p) = clicked
                                    .first()
                                    .and_then(|&i| this.templates.get(i))
                                    .cloned()
                                {
                                    this.open(p);
                                    cx.notify();
                                }
                            })),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .text_sm()
                            .text_color(muted)
                            .child(t!("pipeline.applies_to")),
                    )
                    .child(
                        ButtonGroup::new("applies-to")
                            .outline()
                            .xsmall()
                            .multiple(true)
                            .children(CLASSES.iter().map(|c| {
                                Button::new(*c)
                                    .label(vocab::label("class", c))
                                    .selected(picked_classes.iter().any(|p| p == c))
                            }))
                            .on_click(cx.listener(|this, clicked: &Vec<usize>, _, cx| {
                                this.draft.applies_to.class = clicked
                                    .iter()
                                    .filter_map(|&i| CLASSES.get(i))
                                    .map(|c| c.to_string())
                                    .collect();
                                this.changed(cx);
                            })),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child(if picked_classes.is_empty() {
                                t!("pipeline.fallback")
                            } else {
                                "".into()
                            }),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(div().text_sm().text_color(muted).child(t!("pipeline.add")))
                    .children(NODE_TYPES.iter().map(|t| {
                        let kind = t.kind;
                        Button::new(ElementId::Name(format!("add-{kind}").into()))
                            .xsmall()
                            .outline()
                            .label(format!("＋{}", kind_label(kind)))
                            .on_click(cx.listener(move |this, _, _, cx| this.add_node(kind, cx)))
                    }))
                    .child(div().flex_1())
                    .child(
                        div().w(rems(14.)).child(
                            Input::new(&self.key)
                                .focus_ring(false)
                                .id("pipeline-key")
                                .xsmall(),
                        ),
                    )
                    .child(
                        Button::new("pipeline-save")
                            .small()
                            .primary()
                            .label(t!("pipeline.save"))
                            .disabled(self.error.is_some())
                            .on_click(cx.listener(|this, _, window, cx| this.save(window, cx))),
                    ),
            )
            .child(div().text_xs().text_color(muted).child(t!("pipeline.help")))
            .when_some(self.error.clone(), |el, e| {
                el.child(
                    div()
                        .text_sm()
                        .text_color(theme.danger)
                        .child(format!("! {e}")),
                )
            })
            .when(self.wiring.is_some(), |el| {
                el.child(
                    div()
                        .text_sm()
                        .text_color(theme.primary)
                        .child(t!("pipeline.pick_input")),
                )
            })
            .child(board)
    }
}
