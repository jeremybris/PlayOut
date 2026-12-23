use dioxus::prelude::*;
use playout_shared::translate_vars;
use playout_shared::types::DiscoveredHost;

use crate::components::button::{Button, ButtonVariant};
use crate::components::modal::{Modal, ModalSize};
use crate::i18n::use_t;
use crate::icons::Cast;
use crate::state::ui::{Modal as UiModal, UI_STORE};

/// PlayOut's first start on this PC found PlayOut hosts on the network (main streaming first_start_hosts): offer to
/// pair with one. Picking a host opens Settings › Streaming with its address in the pair form; the host shows the PIN
/// to type (Settings › Streaming › Show PIN on that PC). Once paired, its games, metadata and logins come over, and
/// the Emulation folder downloads (everything but roms, Updates and DLC and texturepacks).
#[component]
pub fn FirstStartHosts(hosts: Vec<DiscoveredHost>, on_close: EventHandler<()>) -> Element {
    let t = use_t();
    let connect = move |host: &DiscoveredHost| {
        UI_STORE.request_pairing(&pairing_address(host));
        on_close.call(());
        UI_STORE.open_modal(UiModal::Settings {
            section: Some("streaming".to_string()),
        });
    };
    let message = match hosts.as_slice() {
        [host] => t.tv(
            "firstStart.messageOne",
            translate_vars! { "name" => &host.name },
        ),
        _ => t.tv(
            "firstStart.messageMany",
            translate_vars! { "count" => hosts.len() },
        ),
    };
    rsx! {
        Modal {
            size: ModalSize::Dialog,
            narrow: true,
            focus_key: "first-start",
            title: t.t("firstStart.title"),
            on_close,
            footer: rsx! {
                Button { focus_key: "first-start:later", on_press: on_close, {t.t("firstStart.notNow")} }
            },
            p { class: "dialog__message", {message} }
            div { class: "first-start__hosts",
                for host in hosts {
                    Button {
                        key: "{host.id}",
                        focus_key: "first-start:host:{host.id}",
                        variant: ButtonVariant::Primary,
                        icon: rsx! { Cast {} },
                        on_press: {
                            let host = host.clone();
                            move |_| connect(&host)
                        },
                        {t.tv("firstStart.connectTo", translate_vars! { "name" => &host.name })}
                    }
                }
            }
        }
    }
}

/// What the pair form gets: `address:port`, or the bare address when the host gave no port (0).
fn pairing_address(host: &DiscoveredHost) -> String {
    if host.port != 0 {
        format!("{}:{}", host.address, host.port)
    } else {
        host.address.clone()
    }
}

// PORT-NOTE: FirstStartHosts.tsx has no test file; this checks its one pure expression.
#[cfg(test)]
mod tests {
    use playout_shared::types::DiscoveredHost;

    use super::pairing_address;

    fn host(port: i64) -> DiscoveredHost {
        DiscoveredHost {
            id: "h".to_string(),
            name: "Living room".to_string(),
            address: "192.168.1.20".to_string(),
            port,
            paired: false,
        }
    }

    #[test]
    fn the_pair_form_gets_the_port_only_when_the_host_gave_one() {
        assert_eq!(pairing_address(&host(47999)), "192.168.1.20:47999");
        assert_eq!(pairing_address(&host(0)), "192.168.1.20");
    }
}
