// What the tests' stand-in for client/src/shell.jsx adds for the text actions,
// the settings gear and the shared card frame main.jsx takes from it.
export const shellActions = (React) => ({
  PERSON_ICON: "", CONTACTS_ICON: "", SETTINGS_ICON: "", CLOSE_ICON: "",
  BackupWordsButton: ({ onClick }) => React.createElement("button", { onClick }, "Hold for backup"),
  CARD_AMOUNT_SIZE: 36,
  BoxFrame: ({ children }) => React.createElement("div", { "data-card": "" }, children),
  useBox: () => "",
  TextAction: ({ onClick, disabled, children, label, pressed }) => React.createElement("button", { type: "button", onClick, disabled, "aria-label": label, "aria-pressed": pressed }, children),
  SettingsGear: ({ label = "Request settings", onClick }) => React.createElement("button", { type: "button", onClick, "aria-label": label }),
});

// The App's one settings gear, for a panel tested without the App: drawn
// from the panel's last `onToggles` report, where it says the gear shows.
export const frameToggles = (React, toggles, label) => toggles?.gear &&
  shellActions(React).SettingsGear({ label, onClick: () => toggles.settings() });
