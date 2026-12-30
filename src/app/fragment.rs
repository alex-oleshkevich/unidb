use std::ops::Range;
use std::rc::Rc;
use std::time::Duration;

use gpui_kit::base::input::{
    FoldRange, HighlightStyleResolver, InputEdit, InputHighlighter, InputHighlighterFactory,
};
use gpui_kit::component::highlighter::SyntaxHighlighter;
use gpui_kit::component::input::{EditorState, Rope};
use gpui_kit::{Context, HighlightStyle, SharedString, Window};

use crate::browse::Field;

const PARSE_TIMEOUT: Duration = Duration::from_millis(8);

// The grammar reads whole statements, so a condition is parsed behind the start of one
struct Fragment {
    start: &'static str,
    inner: SyntaxHighlighter,
}

pub fn highlighter(field: Field) -> InputHighlighterFactory {
    let start = match field {
        Field::Filter => "select * from t where ",
        Field::Order => "select * from t order by ",
    };

    Rc::new(move |language| {
        Some(Box::new(Fragment {
            start,
            inner: SyntaxHighlighter::new(language),
        }))
    })
}

impl InputHighlighter for Fragment {
    fn language(&self) -> SharedString {
        self.inner.language().clone()
    }

    fn update(
        &mut self,
        _: Option<InputEdit>,
        text: &Rope,
        _: bool,
        _: &mut Window,
        _: &mut Context<EditorState>,
    ) {
        let mut statement = text.clone();
        statement.insert(0, self.start);
        self.inner.update(None, &statement, Some(PARSE_TIMEOUT));
    }

    fn styles(
        &self,
        range: &Range<usize>,
        resolver: &dyn HighlightStyleResolver,
    ) -> Vec<(Range<usize>, HighlightStyle)> {
        let shift = self.start.len();
        self.inner
            .styles(&(range.start + shift..range.end + shift), resolver)
            .into_iter()
            .map(|(range, style)| (range.start - shift..range.end - shift, style))
            .collect()
    }

    fn fold_ranges(&self, _: &Rope) -> Vec<FoldRange> {
        Vec::new()
    }
}
