//! VPN tile: turns the WireGuard connection on and off.

use assets::icons::vpn as svg;
use mecha_wayland::mechanix_widgets::prelude::{
    Text, TextContextExt, TextOverflow, TextVariant, text,
};
use mecha_wayland::prelude::*;
use services::{ToggleVpn, VpnStatus, VpnUpdate};

use super::{Borders, DOT_RADIUS, build_tile, label_spacer, tile_quad};
use crate::util::load_icon;

pub struct Vpn {
    icon: Handle<Icon>,
    name: Handle<Text>,
    spacer: Handle<Div>,
    dot: Handle<Div>,
    shield: SpriteId,
    connected: SpriteId,
    borders: Borders,
}

pub struct VpnBuilder {
    pub borders: Borders,
}

impl Build for VpnBuilder {
    type Widget = Vpn;
}

impl Widget for Vpn {
    type Builder = VpnBuilder;

    fn build(b: Self::Builder, me: Handle<Self>, s: &mut Spawner<'_, Self>) -> Self {
        let shield = load_icon(&mut s.resource_mut::<Atlas>(), svg::DEFAULT);
        let connected = load_icon(&mut s.resource_mut::<Atlas>(), svg::CONNECTED);
        let icon = build_tile(me, s, svg::DEFAULT, b.borders);
        let spacer = label_spacer(me, s);
        // Same label as Wi-Fi's SSID; hidden while off, so the icon sits centred.
        let name = s.spawn(
            me,
            text("")
                .variant(TextVariant::LabelLarge)
                .max_lines(1)
                .overflow(TextOverflow::Ellipsis)
                .style(
                    LayoutStyle::default()
                        .max_width(percent(100.0))
                        .padding(Insets::new(px(0.0), percent(5.0), px(0.0), percent(5.0)))
                        .shrink(0.0)
                        .hidden(),
                )
                .color(ColorRole::OnSurfaceVariant),
        );
        let dot = s.spawn(
            me,
            div().style(
                LayoutStyle::default()
                    .size(px(DOT_RADIUS), px(DOT_RADIUS))
                    .absolute()
                    .inset(Insets::new(px(8.0), px(10.0), auto(), auto())),
            ),
        );

        s.on::<Clicked>(me, |ctx, _| ctx.signal(ToggleVpn));
        s.on::<VpnUpdate>(me, render);

        Vpn {
            icon,
            name,
            spacer,
            dot,
            shield,
            connected,
            borders: b.borders,
        }
    }
}

fn render(ctx: &mut Context<'_, Vpn>, update: &VpnUpdate) {
    let (shield, connected, borders) = {
        let me = ctx.me();
        (me.shield, me.connected, me.borders)
    };
    let on = matches!(
        update.status,
        VpnStatus::Connecting | VpnStatus::Connected | VpnStatus::Disconnecting
    );
    let background = if on {
        ctx.color(ColorRole::Surface)
    } else {
        Color::TRANSPARENT
    };
    // Off and without profiles look the same: dim, like Wi-Fi while off.
    let icon_colour = ctx.color(if on {
        ColorRole::OnSurface
    } else {
        ColorRole::OnSecondaryFixedVariant
    });
    let border_colour = ctx.color(ColorRole::SecondaryFixedDim);
    let dot_paint = if update.status == VpnStatus::Connected {
        Paint::Quad(Quad::new(ctx.color(ColorRole::Primary)).radius(DOT_RADIUS / 2.0))
    } else {
        Paint::None
    };
    let sprite = if update.status == VpnStatus::Connected {
        connected
    } else {
        shield
    };
    let label = on.then(|| update.name.clone().unwrap_or_default());
    let display = if label.is_some() {
        Display::Flex
    } else {
        Display::Hidden
    };

    ctx.set_paint(Paint::Quad(tile_quad(background, border_colour, borders)));
    let (icon, name, spacer, dot) = {
        let me = ctx.me();
        (me.icon, me.name, me.spacer, me.dot)
    };
    if let Some(mut gap) = ctx.at(spacer) {
        gap.set_display(display);
    }
    if let Some(mut text) = ctx.at(name) {
        text.set_display(display);
        text.set_text(label.unwrap_or_default());
    }
    if let Some(mut ic) = ctx.at(icon) {
        ic.set_sprite(sprite);
        ic.set_color(icon_colour);
    }
    if let Some(mut d) = ctx.at(dot) {
        d.set_paint(dot_paint);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tiles::borders;
    use mecha_wayland::mechanix_widgets::prelude::FontBook;

    fn app() -> App {
        let mut app = App::new();
        app.add_module(LayoutModule)
            .add_module(PaintModule)
            .add_module(MechanixTheme::dark());
        let mut atlas = Atlas::new();
        let font = atlas.add_font(assets::fonts::GEIST_MONO).unwrap();
        app.insert_resource(atlas);
        app.insert_resource(FontBook::new(font));
        app
    }

    fn shown(app: &App, tile: NodeId) -> (bool, bool, bool) {
        let children = app.children(tile).unwrap();
        let flex = |id| app.component::<LayoutStyle>(id).unwrap().display == Display::Flex;
        let background = match app.component::<Paint>(tile).unwrap() {
            Paint::Quad(quad) => quad.color != Color::TRANSPARENT,
            other => panic!("tile is not a quad: {other:?}"),
        };
        let dot = !matches!(app.component::<Paint>(children[3]).unwrap(), Paint::None);
        assert_eq!(flex(children[1]), flex(children[2]));
        (background, flex(children[2]), dot)
    }

    #[test]
    fn follows_the_vpn_status() {
        let mut app = app();
        let tile = app.spawn(
            app.root(),
            VpnBuilder {
                borders: borders::ALL,
            },
        );
        app.tick();
        for (status, expected) in [
            (VpnStatus::Unavailable, (false, false, false)),
            (VpnStatus::Off, (false, false, false)),
            (VpnStatus::Connecting, (true, true, false)),
            (VpnStatus::Connected, (true, true, true)),
            (VpnStatus::Disconnecting, (true, true, false)),
            (VpnStatus::Off, (false, false, false)),
        ] {
            app.emit(
                VpnUpdate {
                    status,
                    name: Some("proton-NL-42".into()),
                },
                tile,
            );
            app.tick();
            assert_eq!(shown(&app, tile.id()), expected, "{status:?}");
            let label = app.children(tile.id()).unwrap()[2];
            let native = app.widget::<Text>(label).unwrap().native();
            let shown_name = &app
                .widget::<mecha_wayland::prelude::Text>(native)
                .unwrap()
                .string;
            let name = if expected.1 { "proton-NL-42" } else { "" };
            assert_eq!(shown_name, name, "{status:?}");
        }
    }

    #[test]
    fn a_tap_asks_to_toggle() {
        #[derive(Default)]
        struct Toggles(usize);
        impl Resource for Toggles {}
        let mut app = app();
        app.init_resource::<Toggles>()
            .system(|app: &mut App, _: &ToggleVpn| app.resource_mut::<Toggles>().0 += 1);
        let tile = app.spawn(
            app.root(),
            VpnBuilder {
                borders: borders::ALL,
            },
        );
        app.tick();
        app.emit(
            Clicked {
                contact: ContactId::Touch(0),
                position: Point::default(),
            },
            tile,
        );
        app.flush();
        assert_eq!(app.resource::<Toggles>().0, 1);
    }
}
