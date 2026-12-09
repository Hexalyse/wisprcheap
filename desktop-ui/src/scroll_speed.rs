//! Wrapper widget that scales wheel and touchpad scroll deltas for snappier scrolling.

use iced::advanced::layout::{self, Layout};
use iced::advanced::overlay;
use iced::advanced::renderer;
use iced::advanced::widget::{Operation, Tree, Widget, tree};
use iced::advanced::{Clipboard, Shell};
use iced::{Element, Event, Length, Rectangle, Renderer, Size, Theme, Vector, mouse};

pub const LINES_MULTIPLIER: f32 = 1.5;
pub const PIXELS_MULTIPLIER: f32 = 3.0;

pub fn scale_delta(delta: mouse::ScrollDelta, lines: f32, pixels: f32) -> mouse::ScrollDelta {
    match delta {
        mouse::ScrollDelta::Lines { x, y } => mouse::ScrollDelta::Lines {
            x: x * lines,
            y: y * lines,
        },
        mouse::ScrollDelta::Pixels { x, y } => mouse::ScrollDelta::Pixels {
            x: x * pixels,
            y: y * pixels,
        },
    }
}

pub fn fast_scroll<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    ScrollSpeed {
        content: content.into(),
        lines: LINES_MULTIPLIER,
        pixels: PIXELS_MULTIPLIER,
    }
    .into()
}

struct ScrollSpeed<'a, Message> {
    content: Element<'a, Message>,
    lines: f32,
    pixels: f32,
}

impl<Message> Widget<Message, Theme, Renderer> for ScrollSpeed<'_, Message> {
    fn size(&self) -> Size<Length> {
        self.content.as_widget().size()
    }

    fn size_hint(&self) -> Size<Length> {
        self.content.as_widget().size_hint()
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.content.as_widget_mut().layout(tree, renderer, limits)
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        self.content
            .as_widget()
            .draw(tree, renderer, theme, style, layout, cursor, viewport);
    }

    fn tag(&self) -> tree::Tag {
        self.content.as_widget().tag()
    }

    fn state(&self) -> tree::State {
        self.content.as_widget().state()
    }

    fn children(&self) -> Vec<Tree> {
        self.content.as_widget().children()
    }

    fn diff(&self, tree: &mut Tree) {
        self.content.as_widget().diff(tree);
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        self.content
            .as_widget_mut()
            .operate(tree, layout, renderer, operation);
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        if let Event::Mouse(mouse::Event::WheelScrolled { delta }) = event {
            let scaled = Event::Mouse(mouse::Event::WheelScrolled {
                delta: scale_delta(*delta, self.lines, self.pixels),
            });
            self.content.as_widget_mut().update(
                tree, &scaled, layout, cursor, renderer, clipboard, shell, viewport,
            );
            return;
        }
        self.content.as_widget_mut().update(
            tree, event, layout, cursor, renderer, clipboard, shell, viewport,
        );
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        self.content
            .as_widget()
            .mouse_interaction(tree, layout, cursor, viewport, renderer)
    }

    fn overlay<'a>(
        &'a mut self,
        tree: &'a mut Tree,
        layout: Layout<'a>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'a, Message, Theme, Renderer>> {
        self.content
            .as_widget_mut()
            .overlay(tree, layout, renderer, viewport, translation)
    }
}

impl<'a, Message: 'a> From<ScrollSpeed<'a, Message>> for Element<'a, Message> {
    fn from(widget: ScrollSpeed<'a, Message>) -> Self {
        Element::new(widget)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scales_pixel_and_line_scroll_deltas() {
        assert_eq!(
            scale_delta(
                mouse::ScrollDelta::Pixels { x: 2.0, y: -12.0 },
                LINES_MULTIPLIER,
                PIXELS_MULTIPLIER
            ),
            mouse::ScrollDelta::Pixels { x: 6.0, y: -36.0 }
        );
        assert_eq!(
            scale_delta(
                mouse::ScrollDelta::Lines { x: 0.0, y: -3.0 },
                LINES_MULTIPLIER,
                PIXELS_MULTIPLIER
            ),
            mouse::ScrollDelta::Lines { x: 0.0, y: -4.5 }
        );
    }
}
