use std::collections::VecDeque;

use unicode_normalization::UnicodeNormalization;

use crate::ui::{
    draw_dashed_hline, draw_rect, wrap_text, Rect, SysStatus, Ui, COLOR_BLACK, COLOR_WHITE,
};

pub const RATINGS: [&str; 4] = ["Again", "Hard", "Good", "Easy"];
pub const INTERVALS: [&str; 4] = ["<1m", "6m", "10m", "4d"];

const DEFAULT_CARDS: &[(&str, &str)] = &[
    ("Бабушка надвое сказала", "Rien n'est moins sûr"),
    ("Ни свет ни заря", "À l'aube, aux aurores"),
    (
        "Моя хата с краю",
        "Ce n'est pas mon affaire, je ne m'en mêle pas",
    ),
    ("Семь пятниц на неделе", "Il change d'avis comme de chemise"),
    (
        "Они живут как кошка с собакой",
        "Ils s'entendent comme chien et chat",
    ),
    (
        "Тише воды, ниже травы",
        "Discret comme une souris, tout petit",
    ),
    (
        "Попасть пальцем в небо",
        "Se tromper complètement, tomber à côté",
    ),
    ("Дело в шляпе", "C'est dans la poche, l'affaire est faite"),
    (
        "Остаться у разбитого корыта",
        "Tout perdre, se retrouver le bec dans l'eau",
    ),
    (
        "Не всё то золото, что блестит",
        "Tout ce qui brille n'est pas or",
    ),
    ("Утро вечера мудренее", "La nuit porte conseil"),
    (
        "Работа не волк, в лес не убежит",
        "Le travail ne s'enfuira pas, rien ne presse",
    ),
    (
        "Гром не грянет, мужик не перекрестится",
        "On ne craint le danger qu'une fois frappé",
    ),
    ("Нет худа без добра", "À quelque chose malheur est bon"),
    (
        "Тяжело в учении, легко в бою",
        "Plus on sue à l'entraînement, moins on saigne au combat",
    ),
    ("Что посеешь, то и пожнёшь", "On récolte ce que l'on sème"),
    ("Яблоко от яблони недалеко падает", "Tel père, tel fils"),
    (
        "Куй железо, пока горячо",
        "Il faut battre le fer tant qu'il est chaud",
    ),
    (
        "Волков бояться — в лес не ходить",
        "Qui ne risque rien n'a rien",
    ),
    (
        "Он вышел сухим из воды",
        "Il s'en est tiré sans une égratignure",
    ),
    ("Мне не до смеха", "Je n'ai pas du tout envie de rire"),
    (
        "Это не бог весть что",
        "Ce n'est pas extraordinaire, rien de fameux",
    ),
    ("Он спит и видит, как уехать", "Il ne rêve que de partir"),
    ("Не в своей тарелке", "Mal à l'aise, pas dans son assiette"),
    ("Ни рыба ни мясо", "Ni chair ni poisson, sans caractère"),
    (
        "Он человек себе на уме",
        "Il ne dit pas ce qu'il pense vraiment",
    ),
    (
        "Сколько ни бейся, всё без толку",
        "On a beau s'acharner, tout est inutile",
    ),
    (
        "Куда ни кинь, всюду клин",
        "De quelque côté qu'on se tourne, c'est l'impasse",
    ),
    (
        "Дарёному коню в зубы не смотрят",
        "À cheval donné on ne regarde pas la bride",
    ),
    ("Пиши пропало", "C'est fichu, inutile d'y compter"),
];

#[derive(Clone, Debug)]
pub struct Card {
    pub front: String,
    pub back: String,
}

#[derive(Clone, Debug)]
pub struct AnkiState {
    pub cards: Vec<Card>,
    pub queue: VecDeque<usize>,
    pub done: usize,
    pub counts: [usize; 4],
    pub revealed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnkiExit {
    Back,
    Quit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnkiAction {
    ShowAnswer,
    Rate(usize),
    Restart,
    Revert,
    Back,
    Quit,
    None,
}

#[derive(Clone, Copy, Debug)]
pub struct AnkiLayout {
    pub header: Rect,
    pub card: Rect,
    pub action_row: Rect,
    pub rate_btns: [Rect; 4],
    pub back_btn: Rect,
    pub revert_btn: Rect,
}

impl AnkiState {
    pub fn new() -> Self {
        let cards: Vec<Card> = DEFAULT_CARDS
            .iter()
            .map(|(front, back)| Card {
                front: front.nfc().collect(),
                back: back.nfc().collect(),
            })
            .collect();
        let queue: VecDeque<usize> = (0..cards.len()).collect();
        Self {
            cards,
            queue,
            done: 0,
            counts: [0; 4],
            revealed: false,
        }
    }

    pub fn current(&self) -> Option<&Card> {
        let &idx = self.queue.front()?;
        self.cards.get(idx)
    }

    pub fn is_complete(&self) -> bool {
        self.queue.is_empty()
    }

    pub fn rate(&mut self, rating: usize) {
        if rating >= 4 {
            return;
        }
        let idx = match self.queue.pop_front() {
            Some(i) => i,
            None => return,
        };
        self.counts[rating] += 1;
        match rating {
            0 => {
                // Again: re-insert up to 3 cards ahead
                let pos = 3.min(self.queue.len());
                self.queue.insert(pos, idx);
            }
            1 => {
                // Hard: send to back of queue
                self.queue.push_back(idx);
            }
            _ => {
                // Good / Easy: graduate card from session
                self.done += 1;
            }
        }
        self.revealed = false;
    }
}

impl Default for AnkiState {
    fn default() -> Self {
        Self::new()
    }
}

pub fn layout(ui: &Ui) -> AnkiLayout {
    let w = ui.width;
    let h = ui.height;
    let m = ui.margin;
    let cw = ui.char_w;
    let ch = ui.line_h;
    let top = ui.box_top;
    let inner_w = w - 2 * m;

    let header_h = 16 + (3 * ch) / 2;
    let header = Rect::new(m, top, inner_w, header_h);

    let card_y = top + ch / 2 + header_h + 12;
    let card_h = (h - card_y - 232).max(120);
    let card = Rect::new(m, card_y, inner_w, card_h);

    let action_y = h - 216;
    let action_h = 100;
    let action_row = Rect::new(m, action_y, inner_w, action_h);

    let btn_w = (inner_w - 36) / 4;
    let step = btn_w + 12;
    let rate_btns = [
        Rect::new(m, action_y, btn_w, action_h),
        Rect::new(m + step, action_y, btn_w, action_h),
        Rect::new(m + 2 * step, action_y, btn_w, action_h),
        Rect::new(m + 3 * step, action_y, btn_w, action_h),
    ];

    let nav_w = 12 * cw;
    let nav_y = h - 104;
    let nav_h = 92;
    let back_btn = Rect::new(w / 2 - nav_w - 8, nav_y, nav_w, nav_h);
    let revert_btn = Rect::new(w / 2 + 8, nav_y, nav_w, nav_h);

    AnkiLayout {
        header,
        card,
        action_row,
        rate_btns,
        back_btn,
        revert_btn,
    }
}

pub fn hit_test(ui: &Ui, state: &AnkiState, x: u32, y: u32) -> AnkiAction {
    let px = x as i32;
    let py = y as i32;

    if ui.quit_btn.contains(px, py) {
        return AnkiAction::Quit;
    }

    let lay = layout(ui);

    if lay.back_btn.contains(px, py) {
        return AnkiAction::Back;
    }
    if lay.revert_btn.contains(px, py) {
        return AnkiAction::Revert;
    }

    if state.is_complete() {
        if lay.action_row.contains(px, py) {
            return AnkiAction::Restart;
        }
        return AnkiAction::None;
    }

    if state.revealed {
        for (i, r) in lay.rate_btns.iter().enumerate() {
            if r.contains(px, py) {
                return AnkiAction::Rate(i);
            }
        }
        return AnkiAction::None;
    }

    if lay.action_row.contains(px, py) || lay.card.contains(px, py) {
        return AnkiAction::ShowAnswer;
    }

    AnkiAction::None
}

pub fn render(buf: &mut [u8], stride: usize, ui: &mut Ui, state: &AnkiState, status: &SysStatus) {
    buf.fill(COLOR_BLACK);
    ui.draw_status_bar(buf, stride, status);

    let lay = layout(ui);
    let total = state.cards.len();
    let left = state.queue.len();

    // Deck header box
    let deck_title = format!(" Deck: Русский C2 ({}/{}) ", state.done, total);
    ui.draw_box(buf, stride, lay.header, &deck_title);

    let pct = if total > 0 {
        ((state.done * 100) / total).min(100) as u8
    } else {
        100
    };
    let bar_y = lay.header.y + ui.line_h / 2 + 6;
    ui.draw_progress_bar(buf, stride, lay.header.x + 16, bar_y, pct, COLOR_WHITE);

    let left_label = format!("{} left", left);
    let left_x = lay.header.x + 9 * ui.char_w + 116;
    ui.font
        .draw_text(buf, stride, left_x, bar_y, &left_label, COLOR_WHITE);

    // Card box
    ui.draw_box(buf, stride, lay.card, " Card ");

    if let Some(card) = state.current() {
        let split_h = (lay.card.h * 45) / 100;
        let big_cw = ui.font_big.char_w.max(1);
        let big_ch = ui.font_big.line_h;
        let body_cw = ui.char_w.max(1);
        let body_ch = ui.line_h;

        // Top 45%: front prompt (Russian)
        let front_cols = ((lay.card.w - 48) / big_cw).max(1) as usize;
        let front_lines = wrap_text(&card.front, front_cols, 5);
        if !front_lines.is_empty() {
            let block_h = front_lines.len() as i32 * big_ch;
            let mut y = lay.card.y + ((split_h - block_h - 32).max(0) / 2) + 16;
            for line in &front_lines {
                let tw = line.chars().count() as i32 * big_cw;
                let tx = lay.card.x + (lay.card.w - tw) / 2;
                ui.font_big.draw_text(buf, stride, tx, y, line, COLOR_WHITE);
                y += big_ch;
            }
        }

        // Dashed divider at 45% height (2px tall, 14px dash every 24px)
        let div_y = lay.card.y + split_h;
        draw_dashed_hline(
            buf,
            stride,
            lay.card.x + 24,
            div_y,
            (lay.card.w - 48).max(0),
            14,
            24,
            COLOR_WHITE,
        );

        if state.revealed {
            // Bottom 55%: back answer (French)
            let back_cols = ((lay.card.w - 48) / body_cw).max(1) as usize;
            let back_lines = wrap_text(&card.back, back_cols, 4);
            let mut y = div_y + 24;
            for line in &back_lines {
                let tw = line.chars().count() as i32 * body_cw;
                let tx = lay.card.x + (lay.card.w - tw) / 2;
                ui.font.draw_text(buf, stride, tx, y, line, COLOR_WHITE);
                y += body_ch + 4;
            }

            // 4 rating buttons
            let small_cw = ui.font_small.char_w;
            let small_ch = ui.font_small.line_h;
            for (i, &r) in lay.rate_btns.iter().enumerate() {
                draw_rect(buf, stride, r, COLOR_WHITE);
                let top_y = r.y + (r.h - (body_ch + small_ch + 4)) / 2;

                let label = RATINGS[i];
                let lw = label.chars().count() as i32 * body_cw;
                let lx = r.x + (r.w - lw) / 2;
                ui.font
                    .draw_text(buf, stride, lx, top_y, label, COLOR_WHITE);

                let sub = INTERVALS[i];
                let sw = sub.chars().count() as i32 * small_cw;
                let sx = r.x + (r.w - sw) / 2;
                ui.font_small
                    .draw_text(buf, stride, sx, top_y + body_ch + 4, sub, COLOR_WHITE);
            }
        } else {
            ui.draw_button(buf, stride, lay.action_row, "Show answer", false);
        }
    } else {
        // Deck complete summary
        let big_cw = ui.font_big.char_w;
        let big_ch = ui.font_big.line_h;
        let done_title = "Deck complete";
        let tw = done_title.chars().count() as i32 * big_cw;
        let tx = lay.card.x + (lay.card.w - tw) / 2;
        ui.font_big
            .draw_text(buf, stride, tx, lay.card.y + 48, done_title, COLOR_WHITE);

        let mut y = lay.card.y + big_ch + 80;
        for (i, label) in RATINGS.iter().enumerate() {
            let line = format!("{:<6}{:>3}", label, state.counts[i]);
            let lw = line.chars().count() as i32 * ui.char_w;
            let lx = lay.card.x + (lay.card.w - lw) / 2;
            ui.font.draw_text(buf, stride, lx, y, &line, COLOR_WHITE);
            y += ui.line_h + 8;
        }

        ui.draw_button(buf, stride, lay.action_row, "Restart", false);
    }

    // Bottom navigation buttons: Back & Revert
    ui.draw_button(buf, stride, lay.back_btn, "Back", false);
    ui.draw_button(buf, stride, lay.revert_btn, "Revert", false);
}
