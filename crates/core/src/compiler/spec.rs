//! Director's language. Stored as `shots.spec_json`; every enum is English snake_case and is
//! translated for people and prompts through `data/vocab.toml`.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

macro_rules! vocab_enum {
    ($name:ident, $default:ident, [$($v:ident),+ $(,)?]) => {
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
        #[serde(rename_all = "snake_case")]
        #[allow(non_camel_case_types)]
        pub enum $name {
            #[default]
            $default,
            $($v),+
        }
    };
}

vocab_enum!(ShotSize, ms, [els, ls, mls, mcu, cu, ecu]);
vocab_enum!(AngleV, eye, [overhead, high, low, worm]);
vocab_enum!(
    AngleH,
    front,
    [
        front_left,
        left,
        back_left,
        back,
        back_right,
        right,
        front_right
    ]
);
vocab_enum!(Lens, normal, [wide, tele]);
vocab_enum!(
    Movement,
    r#static,
    [
        push_in, pull_out, pan, tilt, dolly, truck, crane, orbit, tracking, handheld, zoom
    ]
);
vocab_enum!(
    Dir,
    left,
    [
        right,
        up,
        down,
        forward,
        backward,
        clockwise,
        counterclockwise
    ]
);
vocab_enum!(Speed, medium, [slow, fast]);
vocab_enum!(Composition, center, [thirds, symmetry, ots, pov, two_shot]);
vocab_enum!(TimeOfDay, day, [night, dawn, dusk]);
vocab_enum!(Beat, setup, [build, turn, climax, release]);
vocab_enum!(Transition, cut, [dissolve, r#match, whip, fade]);
vocab_enum!(ShotClass, dialogue, [action, camera, vfx, establishing]);
vocab_enum!(GenMode, i2v, [first_last, multi_ref, t2v, motion_ref]);

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Blocking {
    pub character_id: i64,
    #[serde(default)]
    pub costume_id: Option<i64>,
    /// Position in frame, e.g. frame left, foreground
    #[serde(default)]
    pub position: String,
    #[serde(default)]
    pub action: String,
    #[serde(default)]
    pub expression: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct ShotSpec {
    pub size: ShotSize,
    pub angle_v: AngleV,
    pub angle_h: AngleH,
    pub dutch: bool,
    pub lens: Lens,
    pub movement: Movement,
    pub move_dir: Option<Dir>,
    pub move_speed: Speed,
    pub composition: Option<Composition>,
    pub blocking: Vec<Blocking>,
    pub location_id: Option<i64>,
    pub time_of_day: Option<TimeOfDay>,
    pub lighting: Option<String>,
    pub emotion: Option<String>,
    /// -1..=3
    pub intensity: i8,
    pub beat: Option<Beat>,
    pub duration_ms: u32,
    pub transition_in: Transition,
    pub class: ShotClass,
    pub fx: Vec<String>,
    pub mode: GenMode,
}

impl Default for ShotSpec {
    fn default() -> Self {
        Self {
            size: ShotSize::ms,
            angle_v: AngleV::eye,
            angle_h: AngleH::front,
            dutch: false,
            lens: Lens::normal,
            movement: Movement::r#static,
            move_dir: None,
            move_speed: Speed::medium,
            composition: None,
            blocking: vec![],
            location_id: None,
            time_of_day: None,
            lighting: None,
            emotion: None,
            intensity: 0,
            beat: None,
            duration_ms: 4000,
            transition_in: Transition::cut,
            class: ShotClass::dialogue,
            fx: vec![],
            mode: GenMode::i2v,
        }
    }
}

pub const MIN_DURATION_MS: u32 = 1000;
pub const MAX_DURATION_MS: u32 = 15000;

impl ShotSpec {
    /// Clamps ranges and corrects `class` with the rules below.
    pub fn normalize(&mut self, has_dialogue: bool) {
        self.intensity = self.intensity.clamp(-1, 3);
        self.duration_ms = self.duration_ms.clamp(MIN_DURATION_MS, MAX_DURATION_MS);
        use ShotSize::*;
        self.class = if !self.fx.is_empty() {
            ShotClass::vfx
        } else if has_dialogue && matches!(self.size, ms | mcu | cu | ecu | mls) {
            ShotClass::dialogue
        } else if self.intensity >= 2 {
            ShotClass::action
        } else if self.movement != Movement::r#static && !has_dialogue {
            ShotClass::camera
        } else if matches!(self.size, els | ls) && self.blocking.iter().all(|b| b.action.is_empty())
        {
            ShotClass::establishing
        } else {
            self.class
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn class_rules() {
        let mut s = ShotSpec {
            size: ShotSize::cu,
            ..Default::default()
        };
        s.normalize(true);
        assert_eq!(s.class, ShotClass::dialogue);
        let mut s = ShotSpec {
            size: ShotSize::els,
            movement: Movement::pan,
            ..Default::default()
        };
        s.normalize(false);
        assert_eq!(s.class, ShotClass::camera);
        let mut s = ShotSpec {
            size: ShotSize::els,
            ..Default::default()
        };
        s.normalize(false);
        assert_eq!(s.class, ShotClass::establishing);
        let mut s = ShotSpec {
            duration_ms: 99_000,
            intensity: 9,
            ..Default::default()
        };
        s.normalize(false);
        assert_eq!(
            (s.duration_ms, s.intensity, s.class),
            (15000, 3, ShotClass::action)
        );
    }
}
