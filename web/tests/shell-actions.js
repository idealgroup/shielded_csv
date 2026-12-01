// What the tests' stand-in for client/src/shell.jsx adds for the text actions,
// the settings toggle and the shared card frame main.jsx takes from it.
export const shellActions = (React) => ({
  PERSON_ICON: "", CONTACTS_ICON: "", SETTINGS_ICON: "", CLOSE_ICON: "",
  BackupWordsButton: ({ onClick }) => React.createElement("button", { onClick }, "Hold for backup"),
  CARD_AMOUNT_SIZE: 36,
  BoxFrame: ({ children }) => React.createElement("div", { "data-card": "" }, children),
  useBox: () => "",
  TextAction: ({ onClick, disabled, children, label, pressed }) => React.createElement("button", { type: "button", onClick, disabled, "aria-label": label, "aria-pressed": pressed }, children),
  SettingsToggle: ({ on, label = "Request settings", disabled, onClick }) => React.createElement("button", { type: "button", onClick, disabled, "aria-label": on ? "Close settings" : label, "aria-pressed": on }, on ? "Close" : "Settings"),
});

// The App's one contacts toggle and one settings toggle, for a panel tested
// without the App: drawn from the panel's last `onToggles` report.
export const frameToggles = (React, toggles, label) => toggles && React.createElement(React.Fragment, null,
  React.createElement("button", { type: "button", "aria-label": "Contacts", "aria-pressed": toggles.contactsOn, disabled: toggles.contactsDisabled, onClick: () => toggles.contacts() }),
  shellActions(React).SettingsToggle({ on: toggles.settingsOn, label, disabled: toggles.settingsDisabled, onClick: () => toggles.settings() }));
