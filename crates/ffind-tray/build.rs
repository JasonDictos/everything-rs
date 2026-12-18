use cxx_qt_build::{CxxQtBuilder, QmlModule};

fn main() {
    CxxQtBuilder::new_qml_module(QmlModule::new("com.ffind.tray").qml_files(["qml/Main.qml"]))
        .qt_module("Gui")
        .qt_module("Qml")
        .qt_module("Quick")
        .qt_module("Widgets")
        .file("src/finder.rs")
        .qrc("res/res.qrc")
        .include_dir("cpp")
        .cpp_file("cpp/app.cpp")
        .build();
}
