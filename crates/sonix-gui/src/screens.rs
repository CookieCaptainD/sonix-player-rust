//! The pages, as gui_init creates them (the `*_screen` globals of the C
//! headers). Each is a screen of its own except the player, a sheet on the
//! top layer.

use crate::lv::{Obj, Ui};

pub type Screen = Ui<Option<Obj>>;

impl Screen {
    /// Whether `o` is this page.
    pub fn is(&self, o: Obj) -> bool {
        self.get() == Some(o)
    }
}

macro_rules! screens {
    ($($name:ident),* $(,)?) => {
        $(pub static $name: Screen = Ui::new(None);)*
        /// Creates every page's screen, the player's sheet excepted.
        pub fn create_all() {
            $( if $name.get().is_none() && !std::ptr::eq(&$name, &PLAYER) { $name.set(Some(Obj::screen())); } )*
        }
    };
}

screens! {
    MAIN_MENU, MUSIC, PLAYER, BROWSER, SETTINGS, DEVOPTIONS, PROCESSESPAGE, SYSTEMPAGE, SYSINFO,
    LIBRARYSCAN, MUSICSETTINGS, POWERSETTINGS, APPEARANCE, LANGUAGE, MEDIALIST, MEDIALIST_TRACKS,
    MEDIALIST_ALBUMS, AUDIOBOOKS, AUDIOBOOKSETTINGS, AUDIOBOOKCONTROLS, AUDIOBOOKSCAN, CHAPTERS,
    LYRICSEARCH, QUEUE, DETAILS, WIRELESS, STREAMING, RADIOPAGE, DACPAGE, RADIOLIST, RADIOSEARCH,
    WIFISETTINGS, BTSETTINGS, BTAUDIO, BTRECEIVERPAGE, AIRPODSPAGE, WIFITRANSFER, AIRPLAY, DLNA,
    SONIXLINK, MOREPAGE, FILESPAGE, TEXTVIEW, IMAGEVIEW, GEARBOYPAGE, GEARBOYPLAY, FLAPPYBIRD,
    METRONOMEPAGE, SEARCH, PLAYLISTPAGE, COLLECTIONSPAGE, COLLECTIONPAGE,
}
