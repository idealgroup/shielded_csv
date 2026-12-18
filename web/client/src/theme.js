// The wallet's appearance: Light, Dark, or System (the device's), this
// browser's choice, kept across sessions and no part of the wallet's backup.
// Each page's head applies it before the first paint (the `dark` class on
// <html>, which Tailwind's dark variant follows); this module applies a new
// choice and, under System, the device switching.

export const THEME_KEY = "shielded_csv_theme";

const systemDark = () => (typeof matchMedia === "function" ? matchMedia("(prefers-color-scheme: dark)") : null);

export function readTheme() {
  try {
    const theme = localStorage.getItem(THEME_KEY);
    return theme === "light" || theme === "dark" ? theme : "system";
  } catch {
    return "system";
  }
}

export function applyTheme(theme = readTheme()) {
  const dark = theme === "dark" || (theme === "system" && !!systemDark()?.matches);
  // The page changes at once, so nothing eases across the change: a colour
  // in transition (a switch's fill, the balance) would trail it, dark on
  // dark for a moment. Reading the layout applies the change with the
  // transitions off (`theme-change`, styles.css).
  const root = document.documentElement;
  if (root.classList.contains("dark") !== dark) {
    root.classList.toggle("theme-change", true);
    root.classList.toggle("dark", dark);
    void root.offsetWidth;
    root.classList.toggle("theme-change", false);
  }
  for (const meta of document.querySelectorAll('meta[name="theme-color"]')) {
    meta.removeAttribute("media");
    meta.content = dark ? "#000000" : "#ffffff";
  }
}

export function saveTheme(theme) {
  try {
    if (theme === "system") localStorage.removeItem(THEME_KEY);
    else localStorage.setItem(THEME_KEY, theme);
  } catch {}
  applyTheme(theme);
}

// The page as chosen now (its browser bar's colour too), and under System
// following the device as it switches.
export function watchSystemTheme() {
  applyTheme();
  const query = systemDark();
  if (!query) return () => {};
  const follow = () => readTheme() === "system" && applyTheme("system");
  query.addEventListener("change", follow);
  return () => query.removeEventListener("change", follow);
}
