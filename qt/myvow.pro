QT += widgets network
CONFIG += c++17
TEMPLATE = lib
CONFIG += shared
TARGET = myvow-ui
isEmpty(VOW_UI_ROOT): error(Use scripts/stage_ui_bootstrap.py and pass VOW_UI_ROOT)
!exists($$VOW_UI_ROOT/qt/include/smallthingz/desktop_ui.hpp): error(Missing pinned shared native desktop UI header)
INCLUDEPATH += $$quote($$VOW_UI_ROOT/qt/include)
SOURCES = main.cpp
RESOURCES = icons.qrc
