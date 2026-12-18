#pragma once

// Small pieces of Qt that have no Rust binding.

// Creates the application (a QApplication: the tray icon and its menu need Qt Widgets
// when the desktop has no native implementation), loads the QML and runs the event
// loop. Returns the exit code.
int ffindTrayRun(const char* qml_url);
// Put text on the clipboard.
void ffindTrayCopy(const char* utf8);
