//! The dialog for the phone line behind a GeoPort Telecom Adapter: the port it takes calls from
//! other computers on, and its phone book

use eframe::egui;
use snow_core::mac::geoport::{LineConfig, PhoneBookEntry};

/// The port suggested for taking calls, past the exchange's ports on this computer
const DEFAULT_LISTEN_PORT: u16 = 47_380;

#[derive(Default)]
pub struct GeoPortLineDialog {
    open: bool,
    listen: bool,
    listen_port: u16,
    book: Vec<PhoneBookEntry>,
    result: Option<LineConfig>,
}

impl GeoPortLineDialog {
    pub fn open(&mut self, config: &LineConfig) {
        self.open = true;
        self.listen = config.listen_port.is_some();
        self.listen_port = config.listen_port.unwrap_or(DEFAULT_LISTEN_PORT);
        self.book = config.book.clone();
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn take_result(&mut self) -> Option<LineConfig> {
        self.result.take()
    }

    /// The settings entered, or why they can't be
    fn config(&self) -> Result<LineConfig, String> {
        let mut book = Vec::with_capacity(self.book.len());
        for e in &self.book {
            let number = e.number.trim();
            let address = e.address.trim();
            if number.is_empty() && address.is_empty() {
                continue;
            }
            if LineConfig::dialled(number).is_empty() {
                return Err(format!("\"{number}\" has no digits to dial"));
            }
            LineConfig::check_address(address).map_err(|e| format!("{number}: {e}"))?;
            if book.iter().any(|b: &PhoneBookEntry| {
                LineConfig::dialled(&b.number) == LineConfig::dialled(number)
            }) {
                return Err(format!("{number} is in the book twice"));
            }
            book.push(PhoneBookEntry {
                number: number.to_string(),
                address: address.to_string(),
            });
        }
        if self.listen && LineConfig::EXCHANGE_PORTS.contains(&self.listen_port) {
            return Err(format!(
                "Ports {} to {} are the exchange's on this computer: take calls on another one",
                LineConfig::EXCHANGE_PORTS.start,
                LineConfig::EXCHANGE_PORTS.end - 1
            ));
        }
        Ok(LineConfig {
            listen_port: self.listen.then_some(self.listen_port),
            book,
        })
    }

    pub fn update(&mut self, ctx: &egui::Context) {
        if !self.open {
            return;
        }

        egui::Modal::new(egui::Id::new("GeoPort phone line")).show(ctx, |ui| {
            ui.set_width(460.0);
            ui.heading("GeoPort phone line");
            ui.label(
                "Numbers in the phone book call the GeoPort line of a Snow on another computer. \
                 Other numbers ring the Snows on this computer.",
            );

            ui.add_space(6.0);
            ui.strong("Incoming calls");
            ui.horizontal(|ui| {
                ui.checkbox(&mut self.listen, "Take calls on UDP port")
                    .on_hover_text(
                        "Calls from other computers come in on this port, from the phone \
                         book's addresses only. Snow asks your router to forward it to this \
                         computer (UPnP); if the router doesn't, forward it yourself. The \
                         computer that calls needs no port open.",
                    );
                ui.add_enabled(
                    self.listen,
                    egui::DragValue::new(&mut self.listen_port).range(1024..=65535),
                );
            });
            ui.add_enabled(
                self.listen,
                egui::Label::new(
                    egui::RichText::new(
                        "Only computers in the phone book get through: to be called, add an \
                     entry with the caller's address (any number; its port doesn't matter).",
                    )
                    .weak(),
                ),
            );
            if self.listen {
                use snow_core::mac::upnp::RouterStatus;
                let text = match snow_core::mac::upnp::status() {
                    RouterStatus::Off => "Router: the port is forwarded once these settings \
                                          apply."
                        .to_string(),
                    RouterStatus::Searching => {
                        ctx.request_repaint_after(std::time::Duration::from_millis(500));
                        "Router: asking it to forward the port...".to_string()
                    }
                    RouterStatus::Forwarded(Some(a)) => {
                        format!("Router: forwards the port here; your public address is {a}.")
                    }
                    RouterStatus::Forwarded(None) => "Router: forwards the port here.".to_string(),
                    RouterStatus::Failed(e) => {
                        format!("Router: no automatic forward ({e}); forward the port yourself.")
                    }
                };
                ui.label(text);
            }

            ui.add_space(6.0);
            ui.strong("Phone book");
            let mut remove = None;
            egui::Grid::new("geoport_phone_book")
                .num_columns(3)
                .show(ui, |ui| {
                    ui.weak("Number");
                    ui.weak("Address (host:port)");
                    ui.end_row();
                    for (i, e) in self.book.iter_mut().enumerate() {
                        ui.add(egui::TextEdit::singleline(&mut e.number).desired_width(110.0));
                        ui.add(
                            egui::TextEdit::singleline(&mut e.address)
                                .desired_width(250.0)
                                .hint_text("example.org:47360"),
                        );
                        if ui
                            .button(egui_material_icons::icons::ICON_DELETE)
                            .on_hover_text("Remove")
                            .clicked()
                        {
                            remove = Some(i);
                        }
                        ui.end_row();
                    }
                });
            if let Some(i) = remove {
                self.book.remove(i);
            }
            if ui.button("Add a number").clicked() {
                self.book.push(PhoneBookEntry::default());
            }

            let config = self.config();
            ui.add_space(6.0);
            if let Err(e) = &config {
                ui.colored_label(ui.visuals().error_fg_color, e);
            }
            ui.separator();
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(config.is_ok(), egui::Button::new("OK"))
                    .clicked()
                {
                    self.result = config.ok();
                    self.open = false;
                }
                if ui.button("Cancel").clicked() {
                    self.open = false;
                }
            });
        });
    }
}
