#include "app.h"

#include <QApplication>
#include <QClipboard>
#include <QIcon>
#include <QQmlApplicationEngine>
#include <QString>
#include <QUrl>

int ffindTrayRun(const char* qml_url) {
    static int argc = 1;
    static char name[] = "ffind-tray";
    static char* argv[] = {name, nullptr};
    QApplication app(argc, argv);
    QApplication::setApplicationName(QStringLiteral("ffind-tray"));
    QApplication::setApplicationDisplayName(QStringLiteral("ffind"));
    QApplication::setDesktopFileName(QStringLiteral("ffind-tray"));
    QApplication::setWindowIcon(QIcon(QStringLiteral(":/ffind/ffind.svg")));
    // Stay in the tray when the search window is hidden.
    QApplication::setQuitOnLastWindowClosed(false);
    QQmlApplicationEngine engine;
    engine.load(QUrl(QString::fromUtf8(qml_url)));
    if (engine.rootObjects().isEmpty()) {
        return 1;
    }
    return QApplication::exec();
}

void ffindTrayCopy(const char* utf8) {
    if (auto* c = QGuiApplication::clipboard()) {
        c->setText(QString::fromUtf8(utf8));
    }
}
