use mecha_wayland::mechanix_widgets::prelude::{
    Slider, SliderChange, SliderContextExt, SliderSize, slider,
};
use mecha_wayland::prelude::*;
use std::time::Duration;

use super::control_style;
use crate::util::load_icon;
use services::{
    BrightnessChanged, BrightnessUnavailable, MAX_BRIGHTNESS, MIN_BRIGHTNESS, SetBrightness,
};

mod svg {
    pub const MEDIUM: &[u8] = include_bytes!("../../assets/brightness/brightness-medium.svg");
}

const ICON_SIZE: f32 = 24.0;
const SLIDER_LENGTH_PERCENT: f32 = 80.0;
const ICON_GAP_PERCENT: f32 = 5.0;
const THROTTLE: Duration = Duration::from_millis(50);

pub struct BrightnessSlider {
    pub slider: Handle<Slider>,
    throttle: TimerId,
    pending: Option<f32>,
}

pub struct BrightnessSliderBuilder;

impl Build for BrightnessSliderBuilder {
    type Widget = BrightnessSlider;
}

impl Widget for BrightnessSlider {
    type Builder = BrightnessSliderBuilder;

    fn build(_: Self::Builder, me: Handle<Self>, s: &mut Spawner<'_, Self>) -> Self {
        *s.component_mut::<LayoutStyle>(me).unwrap() = control_style();

        let icon_sprite = load_icon(&mut s.resource_mut::<Atlas>(), svg::MEDIUM);

        let row = s.spawn(
            me,
            div().style(
                LayoutStyle::default()
                    .row()
                    .width(percent(100.0))
                    .height(percent(100.0))
                    .center()
                    .gap(percent(ICON_GAP_PERCENT)),
            ),
        );

        s.spawn(
            row,
            icon(icon_sprite)
                .style(LayoutStyle::default().shrink(0.0))
                .size(Size::new(ICON_SIZE, ICON_SIZE))
                .color(s.color(ColorRole::OnSurface)),
        );

        let slider_handle = s.spawn(
            row,
            slider()
                .value(MIN_BRIGHTNESS)
                .range(MIN_BRIGHTNESS, MAX_BRIGHTNESS)
                .length(percent(SLIDER_LENGTH_PERCENT))
                .style(LayoutStyle::default().height(percent(100.0)))
                .size(SliderSize::Small)
                .tick_height(percent(80.0))
                .tick_gap(4.0)
                .show_value(false)
                // Until mxbrightnessd answers: without it nothing can be set.
                .disabled(true),
        );
        let throttle = s.add_timeout(THROTTLE, |ctx, event| {
            if let Some(value) = ctx.me().pending.take() {
                ctx.signal(SetBrightness(value));
                ctx.start_timer(event.id);
            }
        });
        s.on::<SliderChange>(slider_handle, |ctx, event| {
            let value = event.value;
            let throttle = ctx.me().throttle;
            if ctx.timer_running(throttle) {
                ctx.me().pending = Some(value);
            } else {
                ctx.signal(SetBrightness(value));
                ctx.start_timer(throttle);
            }
        });

        s.on::<BrightnessChanged>(me, |ctx, event| {
            let slider = ctx.me().slider;
            if let Some(mut slider) = ctx.at(slider) {
                slider.set_disabled(false);
                // The first tick is the daemon's floor, so the whole track
                // is reachable.
                slider.set_range(event.minimum, MAX_BRIGHTNESS);
                // Don't yank the thumb while the user is moving it.
                if slider.me().is_dragging() {
                    return;
                }
                slider.set_value(event.value);
            }
        });
        s.on::<BrightnessUnavailable>(me, |ctx, _| {
            let slider = ctx.me().slider;
            if let Some(mut slider) = ctx.at(slider) {
                slider.set_disabled(true);
            }
        });

        BrightnessSlider {
            slider: slider_handle,
            throttle,
            pending: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn disabled(app: &App, me: Handle<BrightnessSlider>) -> bool {
        let slider = app.widget::<BrightnessSlider>(me).unwrap().slider;
        app.widget::<Slider>(slider).unwrap().is_disabled()
    }

    #[test]
    fn follows_whether_the_daemon_answers() {
        let mut app = App::new();
        app.add_module(LayoutModule)
            .add_module(PaintModule)
            .add_module(WindowModule)
            .add_module(MechanixTheme::dark())
            .add_module(RingModule::default())
            .add_module(TimerModule);
        app.insert_resource(Atlas::new());
        let window = app.spawn(app.root(), window());
        let me = app.spawn(window, BrightnessSliderBuilder);
        app.tick();
        assert!(disabled(&app, me), "disabled until the daemon answers");

        let changed = BrightnessChanged {
            value: 0.4,
            minimum: 0.05,
        };
        app.emit(changed, vec![me.id()]);
        app.tick();
        assert!(!disabled(&app, me));

        app.emit(BrightnessUnavailable, vec![me.id()]);
        app.tick();
        assert!(disabled(&app, me));
    }
}
