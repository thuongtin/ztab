//! The status bar item and its menu.

use super::*;

pub(crate) struct MenuParts {
    pub(crate) item: Retained<NSStatusItem>,
    pub(crate) menu: Retained<NSMenu>,
    _target: Retained<MenuTarget>,
    /// Status lines (disabled items).
    pub(crate) ax: Retained<NSMenuItem>,
    pub(crate) screen: Retained<NSMenuItem>,
    pub(crate) secure: Retained<NSMenuItem>,
    pub(crate) secure_sep: Retained<NSMenuItem>,
    pub(crate) img_normal: Option<Retained<NSImage>>,
    pub(crate) img_secure: Option<Retained<NSImage>>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "ZTabMenuTarget"]
    #[ivars = ()]
    struct MenuTarget;

    unsafe impl NSObjectProtocol for MenuTarget {}

    unsafe impl NSMenuDelegate for MenuTarget {
        #[unsafe(method(menuWillOpen:))]
        fn menu_will_open(&self, _menu: &NSMenu) {
            if let Some(st) = state() {
                let t = Instant::now();
                st.refresh_menu();
                log(&format!("status menu opened (refresh {:.1} ms)", ms_since(t)));
            }
        }
    }

    impl MenuTarget {
        #[unsafe(method(openSetup:))]
        fn open_setup(&self, _sender: Option<&AnyObject>) {
            if let Some(st) = state() {
                st.show_setup("status menu");
            }
        }

        #[unsafe(method(openSettings:))]
        fn open_settings_window(&self, _sender: Option<&AnyObject>) {
            if let Some(st) = state() {
                st.show_settings();
            }
        }

        #[unsafe(method(quit:))]
        fn quit(&self, _sender: Option<&AnyObject>) {
            log("quit from menu");
            log_flush(Duration::from_millis(300));
            let mtm = MainThreadMarker::from(self);
            NSApplication::sharedApplication(mtm).terminate(None);
        }
    }
);

impl MenuTarget {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(());
        unsafe { msg_send![super(this), init] }
    }
}

fn menu_item(
    mtm: MainThreadMarker,
    title: &str,
    action: Option<Sel>,
    key: &str,
    target: &MenuTarget,
) -> Retained<NSMenuItem> {
    let item = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            NSMenuItem::alloc(mtm),
            &NSString::from_str(title),
            action,
            &NSString::from_str(key),
        )
    };
    if action.is_some() {
        unsafe { item.setTarget(Some(target)) };
    }
    item
}

pub(crate) fn symbol(name: &str) -> Option<Retained<NSImage>> {
    let img = NSImage::imageWithSystemSymbolName_accessibilityDescription(
        &NSString::from_str(name),
        Some(&NSString::from_str("ZTab")),
    );
    match &img {
        Some(i) => i.setTemplate(true),
        None => log(&format!("SF Symbol {name:?} not found")),
    }
    img
}

pub(crate) fn build_status_item(mtm: MainThreadMarker) -> MenuParts {
    let target = MenuTarget::new(mtm);
    let item = NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
    let img_normal = symbol(SYMBOL_NORMAL);
    let img_secure = symbol(SYMBOL_SECURE);
    if let Some(button) = item.button(mtm) {
        if let Some(img) = &img_normal {
            button.setImage(Some(img));
        } else {
            button.setTitle(&NSString::from_str("⌥⇥"));
        }
        button.setToolTip(Some(&NSString::from_str("ZTab — Option+Tab window switcher")));
    }

    let menu = NSMenu::new(mtm);
    menu.setAutoenablesItems(false);
    let secure = menu_item(mtm, "⚠ Secure input is on — ⌥Tab is paused by macOS", None, "", &target);
    secure.setEnabled(false);
    secure.setHidden(true);
    menu.addItem(&secure);
    let secure_sep = NSMenuItem::separatorItem(mtm);
    secure_sep.setHidden(true);
    menu.addItem(&secure_sep);
    let header = menu_item(mtm, "ZTab — hold ⌥ and press Tab", None, "", &target);
    header.setEnabled(false);
    menu.addItem(&header);
    let hint = menu_item(mtm, "⌥` cycles windows of the current app", None, "", &target);
    hint.setEnabled(false);
    menu.addItem(&hint);
    menu.addItem(&NSMenuItem::separatorItem(mtm));
    // Permission status lines (the menu's delegate refreshes them when it opens) and the Set up
    // window, which grants them.
    let ax = menu_item(mtm, "Accessibility", None, "", &target);
    ax.setEnabled(false);
    menu.addItem(&ax);
    let screen = menu_item(mtm, "Screen Recording", None, "", &target);
    screen.setEnabled(false);
    menu.addItem(&screen);
    let setup_item = menu_item(mtm, SETUP_MENU_TITLE, Some(sel!(openSetup:)), "", &target);
    menu.addItem(&setup_item);
    menu.addItem(&NSMenuItem::separatorItem(mtm));
    let settings_item = menu_item(mtm, "Settings…", Some(sel!(openSettings:)), ",", &target);
    menu.addItem(&settings_item);
    menu.addItem(&NSMenuItem::separatorItem(mtm));
    let quit = menu_item(mtm, "Quit ZTab", Some(sel!(quit:)), "q", &target);
    menu.addItem(&quit);
    menu.setDelegate(Some(objc2::runtime::ProtocolObject::from_ref(&*target)));
    item.setMenu(Some(&menu));

    MenuParts { item, menu, _target: target, ax, screen, secure, secure_sep, img_normal, img_secure }
}

/// Lay the status menu out once, with every item visible, so the text measuring and font loading
/// of its first opening happen at launch and not while the user clicks the icon.
pub(crate) fn warm_up_menu(parts: &MenuParts) {
    let t = Instant::now();
    let was_hidden = (parts.secure.isHidden(), parts.secure_sep.isHidden());
    parts.secure.setHidden(false);
    parts.secure_sep.setHidden(false);
    parts.menu.update();
    let size = parts.menu.size();
    parts.secure.setHidden(was_hidden.0);
    parts.secure_sep.setHidden(was_hidden.1);
    log(&format!("status menu warm-up: {:.1} ms ({:.0}x{:.0})", ms_since(t), size.width, size.height));
}
