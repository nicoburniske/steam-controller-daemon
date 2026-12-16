use crate::keyboard::{Half, Keyboard};
use crate::theme::{Theme, ThemeColors};
use blit::{Easing, FrameInfo, LogicalPoint, LogicalRect, Sides, Size, Tree, Tween, input::Input};
use blit_cpu::{Argb8888, Renderer, RendererConfig, Scanline, VecBuffer};
use blit_gui::{
    color::Color,
    rectangle::Rectangle,
    shadow::Shadow,
    style::Border,
    text::{FontId, HorizontalAlign, Text, TextOptions, TextStyle, VerticalAlign},
};
use blit_text_parley::parley::{FontFamilyName, fontique::Blob};
use blit_widget::layout::{Sizing, absolute, absolute::Anchor, flex, rect};
use evdev::KeyCode;
use scd::{ControllerButton, Error, Result};
use std::{sync::Arc, time::Instant};

const KEY_RADIUS: f32 = 1.0;
const BORDER_WIDTH: f32 = 2.0;

type Backend = Renderer<VecBuffer<Argb8888>, Scanline>;
type Ui<'a> = blit::Ui<'a, Backend>;

pub struct KeyboardRenderer {
    renderer: Backend,
    tree: Tree<Backend>,
    scale: u32,
    theme: Theme,
    started_at: Instant,
}

#[derive(Clone, Copy)]
enum ControllerHint {
    Face(&'static str),
    Trigger(&'static str),
    Paddle(&'static str),
    Control(&'static str),
}

impl KeyboardRenderer {
    pub fn new(font: Box<[u8]>, theme: Theme, width: u32, height: u32, scale: u32) -> Result<Self> {
        let [physical_width, physical_height] = scaled_size(width, height, scale)?;
        let mut text = blit_text_parley::Backend::default();
        let mut families = Vec::new();
        for (id, _) in text
            .fonts
            .collection
            .register_fonts(Blob::new(Arc::new(font)), None)
        {
            if let Some(name) = text.fonts.collection.family_name(id) {
                families.push(FontFamilyName::Named(name.to_owned().into()));
            }
        }
        if families.is_empty() {
            return Err(Error::message("could not load keyboard font"));
        }
        let text = text.font(FontId::default(), families);
        let mut renderer = Renderer::new(
            VecBuffer::new(physical_width as usize, physical_height as usize),
            Box::new(text),
            RendererConfig::default(),
        )
        .strategy(Scanline::default());
        renderer.set_scale(scale as f32);
        Ok(Self {
            renderer,
            tree: Tree::default(),
            scale,
            theme,
            started_at: Instant::now(),
        })
    }

    pub fn resize(&mut self, width: u32, height: u32, scale: u32) -> Result<()> {
        let [physical_width, physical_height] = scaled_size(width, height, scale)?;
        let screen = self.renderer.screen();
        if [screen.width as u32, screen.height as u32] == [physical_width, physical_height]
            && self.scale == scale
        {
            return Ok(());
        }
        self.renderer
            .buffer_mut()
            .resize(physical_width as usize, physical_height as usize);
        self.scale = scale;
        self.renderer.set_scale(scale as f32);
        self.renderer.invalidate_all();
        Ok(())
    }

    pub fn render(&mut self, keyboard: &Keyboard) {
        let time = self.started_at.elapsed();
        let colors = &self.theme.colors;
        let [width, height] = self.physical_size();
        self.renderer.reset_frame();
        self.tree.build(
            &mut self.renderer,
            FrameInfo::new(Size::new(
                width as f32 / self.scale as f32,
                height as f32 / self.scale as f32,
            )),
            time,
            Input::None,
            |ui| build(ui, keyboard, colors),
        );
        self.tree.layout(&mut self.renderer);
        self.tree.paint(
            &mut self.renderer,
            |renderer, area, radius| renderer.push_clip(area, radius),
            |renderer| renderer.pop_clip(),
        );
        self.renderer.render(1);
    }

    pub fn animation_pending(&self) -> bool {
        self.tree.next_wake().is_some()
    }

    pub fn pixels(&self) -> &[Argb8888] {
        self.renderer.buffer().pixels()
    }

    pub fn physical_size(&self) -> [u32; 2] {
        let screen = self.renderer.screen();
        [screen.width as u32, screen.height as u32]
    }
}

fn build(ui: Ui<'_>, keyboard: &Keyboard, colors: &ThemeColors) {
    let screen = ui.screen();
    let mut root = ui.layout(rect::new());
    root.insert(
        Rectangle::new()
            .background(colors.background.color())
            .border(Border::new(BORDER_WIDTH, colors.border.color()))
            .radius(KEY_RADIUS),
    );

    let bindings = keyboard.bindings();
    let grid = screen.inset(Sides::all(BORDER_WIDTH));
    let pointers = [Half::Left, Half::Right].map(|half| {
        let inset_x = 19.0_f32.min(grid.width * 0.5);
        let inset_y = 19.0_f32.min(grid.height * 0.5);
        (
            half,
            keyboard
                .pointer(half)
                .and_then(|position| half.project(position))
                .map(|[x, y]| LogicalPoint {
                    x: (grid.x + grid.width * x)
                        .clamp(grid.x + inset_x, grid.x + grid.width - inset_x),
                    y: (grid.y + grid.height * y)
                        .clamp(grid.y + inset_y, grid.y + grid.height - inset_y),
                }),
        )
    });

    let keys = root.scope();
    let centered = TextOptions::new()
        .horizontal_align(HorizontalAlign::Center)
        .vertical_align(VerticalAlign::Center);
    keyboard.for_each_key(
        grid.width,
        grid.height,
        |slot, primary, secondary, target, [x, y, width, height], active, special| {
            let cell = LogicalRect {
                x: grid.x + x,
                y: grid.y + y,
                width,
                height,
            };
            let hovered = pointers
                .iter()
                .any(|(_, pointer)| pointer.is_some_and(|pointer| cell.contains(pointer)));
            let pressed = pointers.iter().any(|(half, pointer)| {
                pointer.is_some_and(|pointer| cell.contains(pointer)) && keyboard.pressed(*half)
            });
            let hint = target.and_then(|target| {
                bindings
                    .iter()
                    .filter(|(_, configured)| {
                        *configured == target
                            || target == KeyCode::KEY_LEFTSHIFT
                                && matches!(
                                    *configured,
                                    KeyCode::KEY_LEFTSHIFT | KeyCode::KEY_RIGHTSHIFT
                                )
                    })
                    .filter_map(|(input, _)| ControllerHint::from(input))
                    .min_by_key(|hint| match hint {
                        ControllerHint::Face(_) => 0,
                        ControllerHint::Trigger(_) => 1,
                        ControllerHint::Paddle(_) => 2,
                        ControllerHint::Control(_) => 3,
                    })
            });
            let left_side = cell.x + cell.width * 0.5 < grid.x + grid.width * 0.5;
            let mut key = root
                .child()
                .key(keys, u16::from_be_bytes([slot.row, slot.key]))
                .item(cell.inset(Sides::all(2.0)))
                .layout(flex::column());
            let down = pressed || active;
            let press = key
                .animate(
                    f32::from(down),
                    Tween::new(if down { 0.045 } else { 0.110 }, Easing::EASE_OUT_QUAD),
                )
                .value()
                .clamp(0.0, 1.0);
            let background = if hovered {
                colors.hover.color()
            } else if special && primary != "Space" {
                colors.special.color()
            } else {
                colors.key.color()
            };
            let pressed_color = colors.pressed.color();
            let [r, g, b, a] = [
                (background.red, pressed_color.red),
                (background.green, pressed_color.green),
                (background.blue, pressed_color.blue),
                (background.alpha, pressed_color.alpha),
            ]
            .map(|(from, to)| (from as f32 * (1.0 - press) + to as f32 * press).round() as u8);
            let text = if primary == "Space" {
                Color::TRANSPARENT
            } else if hovered && press < 0.35 {
                colors.key.color()
            } else if press >= 0.35 {
                colors.pressed_foreground.color()
            } else {
                colors.foreground.color()
            };
            key.insert(
                Rectangle::new()
                    .background(Color::rgba(r, g, b, a))
                    .radius(KEY_RADIUS),
            );
            if press > 0.0 {
                let mut shadow = colors.shadow.color();
                shadow.alpha = (shadow.alpha as f32 * press * (230.0 / 255.0)).round() as u8;
                key.insert(
                    Shadow::new(shadow)
                        .radius(KEY_RADIUS)
                        .offset(LogicalPoint::new(0.0, 8.0))
                        .blur(10.0)
                        .inset(true),
                );
            }
            if let Some(secondary) = secondary {
                key.child()
                    .item(
                        flex::item()
                            .width(Sizing::grow())
                            .height(Sizing::Percent(0.42)),
                    )
                    .insert(
                        Text::new(secondary)
                            .style(TextStyle::new().size(14.0).color(if hovered && !down {
                                colors.dim.color()
                            } else {
                                colors.muted.color()
                            }))
                            .options(centered),
                    );
            }
            {
                let mut label = key
                    .child()
                    .item(flex::item().grow())
                    .layout(flex::row())
                    .pad(Sides::xy(
                        if special { 10.0 } else { 2.0 },
                        if secondary.is_some() { 7.0 } else { 2.0 },
                    ));
                label.child().item(flex::item().grow()).insert(
                    Text::new(primary)
                        .style(
                            TextStyle::new()
                                .size(if special { 17.0 } else { 22.0 })
                                .color(text),
                        )
                        .options(
                            centered
                                .horizontal_align(if !special || primary == "Space" {
                                    HorizontalAlign::Center
                                } else if left_side {
                                    HorizontalAlign::Left
                                } else {
                                    HorizontalAlign::Right
                                })
                                .vertical_align(if secondary.is_some() {
                                    VerticalAlign::Bottom
                                } else {
                                    VerticalAlign::Center
                                }),
                        ),
                );
            }
            if let Some(hint) = hint {
                let (label, background, text, width) = match hint {
                    ControllerHint::Face(label) => (
                        label,
                        colors.pressed.color(),
                        colors.pressed_foreground.color(),
                        24.0,
                    ),
                    ControllerHint::Trigger(label) => {
                        (label, colors.hover.color(), colors.key.color(), 36.0)
                    }
                    ControllerHint::Paddle(label) => (
                        label,
                        colors.hint_paddle.color(),
                        colors.foreground.color(),
                        36.0,
                    ),
                    ControllerHint::Control(label) => (
                        label,
                        colors.hint_control.color(),
                        colors.foreground.color(),
                        44.0,
                    ),
                };
                let face = matches!(hint, ControllerHint::Face(_));
                let left = primary == "Space" || !left_side;
                let anchor = if left { Anchor::Left } else { Anchor::Right };
                let key_id = key.id();
                let mut badge = key.child().place(
                    key_id,
                    absolute::place()
                        .target_anchor(anchor)
                        .child_anchor(anchor)
                        .x(if left { 8.0 } else { -8.0 })
                        .width(width)
                        .height(24.0),
                );
                badge.insert(
                    Rectangle::new()
                        .background(background)
                        .border(Border::new(
                            if face { 2.0 } else { 0.0 },
                            colors.key.color(),
                        ))
                        .radius(if face { 12.0 } else { 4.0 }),
                );
                badge.insert(
                    Text::new(label)
                        .style(TextStyle::new().size(11.0).color(text))
                        .options(centered),
                );
            }
        },
    );

    for (_, pointer) in pointers {
        let Some(pointer) = pointer else {
            continue;
        };
        for (diameter, color, opacity) in [
            (35.0, colors.hint_control.color(), 0.84),
            (24.0, colors.pressed.color(), 1.0),
        ] {
            root.child()
                .item(LogicalRect::new(
                    pointer.x - diameter / 2.0,
                    pointer.y - diameter / 2.0,
                    diameter,
                    diameter,
                ))
                .insert(
                    Rectangle::new()
                        .background(color)
                        .radius(diameter / 2.0)
                        .opacity(opacity),
                );
        }
    }
}

fn scaled_size(width: u32, height: u32, scale: u32) -> Result<[u32; 2]> {
    if width == 0 || height == 0 || scale == 0 {
        return Err(Error::message("keyboard dimensions must be nonzero"));
    }
    Ok([
        width
            .checked_mul(scale)
            .ok_or_else(|| Error::message("keyboard width is too large"))?,
        height
            .checked_mul(scale)
            .ok_or_else(|| Error::message("keyboard height is too large"))?,
    ])
}

impl ControllerHint {
    fn from(input: ControllerButton) -> Option<Self> {
        Some(match input {
            ControllerButton::A => Self::Face("A"),
            ControllerButton::B => Self::Face("B"),
            ControllerButton::X => Self::Face("X"),
            ControllerButton::Y => Self::Face("Y"),
            ControllerButton::LeftTriggerClick => Self::Trigger("LT"),
            ControllerButton::RightTriggerClick => Self::Trigger("RT"),
            ControllerButton::L4 => Self::Paddle("L4"),
            ControllerButton::L5 => Self::Paddle("L5"),
            ControllerButton::R4 => Self::Paddle("R4"),
            ControllerButton::R5 => Self::Paddle("R5"),
            ControllerButton::DpadUp
            | ControllerButton::DpadDown
            | ControllerButton::DpadLeft
            | ControllerButton::DpadRight => return None,
            ControllerButton::Qam => Self::Control("QAM"),
            ControllerButton::R3 => Self::Control("R3"),
            ControllerButton::View => Self::Control("View"),
            ControllerButton::Rb => Self::Control("RB"),
            ControllerButton::Menu => Self::Control("Menu"),
            ControllerButton::L3 => Self::Control("L3"),
            ControllerButton::Steam => Self::Control("Steam"),
            ControllerButton::Lb => Self::Control("LB"),
            ControllerButton::RightStickTouch => Self::Control("RST"),
            ControllerButton::RightPadTouch => Self::Control("RPT"),
            ControllerButton::RightPadClick => Self::Control("RPC"),
            ControllerButton::LeftStickTouch => Self::Control("LST"),
            ControllerButton::LeftPadTouch => Self::Control("LPT"),
            ControllerButton::LeftPadClick => Self::Control("LPC"),
            ControllerButton::RightGripTouch => Self::Control("RGT"),
            ControllerButton::LeftGripTouch => Self::Control("LGT"),
        })
    }
}
