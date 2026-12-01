// What the tests' stand-in for client/src/shell.jsx adds for the text actions
// the Contacts and Settings toggles (home's corners, Request's foot) and the shared card frame main.jsx takes from it.
export const shellActions = (React) => ({
  PERSON_ICON: "", SETTINGS_ICON: "", CLOSE_ICON: "",
  // One frame for the history, contacts and settings: here only its content.
  BoxFrame: ({ children }) => React.createElement("div", null, children), useBox: () => "",
  TextAction: ({ onClick, disabled, children, label, pressed }) => React.createElement("button", { type: "button", onClick, disabled, "aria-label": label, "aria-pressed": pressed }, children),
  PeopleToggles: ({ contacts, back, settingsOn, onContacts, onSettings }) => React.createElement(React.Fragment, null,
    React.createElement("button", { onClick: onContacts, "aria-label": contacts ? back.aria : "Contacts", "aria-pressed": contacts }, contacts ? back.label : "Contacts"),
    // Request's foot has no settings: they are home's.
    onSettings && React.createElement("button", { onClick: onSettings, "aria-label": settingsOn ? "Close settings" : "Request settings", "aria-pressed": settingsOn }, settingsOn ? "Close" : "Settings")),
});
