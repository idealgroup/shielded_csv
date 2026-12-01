// What the tests' stand-in for client/src/shell.jsx adds for the text actions,
// the toggles under the tab bar and the shared card frame main.jsx takes from it.
export const shellActions = (React) => ({
  PERSON_ICON: "", SETTINGS_ICON: "", CLOSE_ICON: "",
  BackupWordsButton: ({ onClick }) => React.createElement("button", { onClick }, "Hold for backup"),
  CARD_AMOUNT_SIZE: 36,
  BoxFrame: ({ children }) => React.createElement("div", { "data-card": "" }, children),
  useBox: () => "",
  TextAction: ({ onClick, disabled, children, label, pressed }) => React.createElement("button", { type: "button", onClick, disabled, "aria-label": label, "aria-pressed": pressed }, children),
  PeopleToggles: ({ contacts, back, settingsOn, settingsLabel = "Request settings", disabled, onContacts, onSettings }) => React.createElement(React.Fragment, null,
    React.createElement("button", { onClick: onContacts, disabled, "aria-label": contacts ? back.aria : "Contacts", "aria-pressed": contacts }, contacts ? back.label : "Contacts"),
    React.createElement("button", { onClick: onSettings, disabled, "aria-label": settingsOn ? "Close settings" : settingsLabel, "aria-pressed": settingsOn }, settingsOn ? "Close" : "Settings")),
});
