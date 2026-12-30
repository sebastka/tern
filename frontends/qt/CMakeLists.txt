qt_standard_project_setup()

qt_add_executable(tern
    src/main.cpp
    src/core.cpp
    src/foldermodel.cpp
    src/messagelistmodel.cpp
    src/messageview.cpp
    src/autocryptdialog.cpp
    src/sievewindow.cpp
    src/sourcewindow.cpp
    src/configwindow.cpp
    src/delegates.cpp
    src/look.cpp
    src/messagebar.cpp
    src/sound.cpp
    src/tray.cpp
    src/composewindow.cpp
    src/mainwindow.cpp
    src/profilepicker.cpp
)

# The app icon, embedded for the window icon (works without installing).
qt_add_resources(tern "icons"
    PREFIX "/"
    FILES icons/fr.karlsen.Tern.svg)

# Icons for desktops whose theme lacks them or can't be loaded (Qt's fallback
# theme). One drawing in the text color each; two themes come out, for light
# and dark windows. `<other name>=<drawing>` where names share one.
set(TERN_ICON_ALIASES
    archive-insert=mail-archive
    dialog-password=password-copy
    document-save-as=document-save
    folder-documents=mail-archive
    mail-folder-sent=mail-send
    mail-forwarded=mail-forward
    mail-mark-read=mail-read
    mail-mark-unread=mail-unread
    mail-replied=mail-reply-sender
    text-plain=text-x-generic
    user-trash=edit-delete
    x-office-document=text-x-generic)
file(GLOB TERN_ICON_SOURCES CONFIGURE_DEPENDS "${CMAKE_CURRENT_SOURCE_DIR}/icons/fallback/*.svg")
set(TERN_ICON_DIR "${CMAKE_CURRENT_BINARY_DIR}/icon-themes")
set(TERN_ICON_FILES "")
foreach(theme IN ITEMS "tern;#3b4045" "tern-dark;#d5d8db")
    list(GET theme 0 name)
    list(GET theme 1 color)
    file(CONFIGURE OUTPUT "${TERN_ICON_DIR}/${name}/index.theme" CONTENT
"[Icon Theme]
Name=${name}
Comment=Built into Tern
Directories=actions
[actions]
Size=24
MinSize=8
MaxSize=512
Type=Scalable
")
    list(APPEND TERN_ICON_FILES "${TERN_ICON_DIR}/${name}/index.theme")
    foreach(source IN LISTS TERN_ICON_SOURCES)
        set_property(DIRECTORY APPEND PROPERTY CMAKE_CONFIGURE_DEPENDS "${source}")
        get_filename_component(icon "${source}" NAME_WE)
        file(READ "${source}" svg)
        string(REPLACE "currentColor" "${color}" svg "${svg}")
        set(names ${icon})
        foreach(alias IN LISTS TERN_ICON_ALIASES)
            if(alias MATCHES "^(.+)=${icon}$")
                list(APPEND names ${CMAKE_MATCH_1})
            endif()
        endforeach()
        foreach(n IN LISTS names)
            file(CONFIGURE OUTPUT "${TERN_ICON_DIR}/${name}/actions/${n}.svg" CONTENT "${svg}" @ONLY)
            list(APPEND TERN_ICON_FILES "${TERN_ICON_DIR}/${name}/actions/${n}.svg")
        endforeach()
    endforeach()
endforeach()
qt_add_resources(tern "icon-themes"
    PREFIX "/icon-themes"
    BASE "${TERN_ICON_DIR}"
    FILES ${TERN_ICON_FILES})

target_include_directories(tern PRIVATE
    "${TERN_FFI_INCLUDE_DIR}"           # tern-ffi/src/lib.rs.h, rust/cxx.h
    "${PROJECT_SOURCE_DIR}/crates"      # tern-ffi/include/sink.h
)

target_link_libraries(tern PRIVATE
    tern_ffi
    Qt6::DBus
    Qt6::Widgets
    Qt6::WebEngineCore
    Qt6::WebEngineWidgets
    PkgConfig::CANBERRA
)

# cargo (re)generates the bridge headers during the build. Declaring them as
# by-products of a step that runs after cargo tells Ninja they can change
# mid-build, so every source including them is recompiled. Without this, files
# that didn't change themselves kept the old struct layouts (and the linker
# could pick a stale inline copy constructor).
add_custom_target(tern_ffi_headers
    COMMAND "${CMAKE_COMMAND}" -E true
    BYPRODUCTS
        "${TERN_FFI_INCLUDE_DIR}/tern-ffi/src/lib.rs.h"
        "${TERN_FFI_INCLUDE_DIR}/rust/cxx.h"
    COMMENT "Checking generated cxx headers"
    VERBATIM)
add_dependencies(tern_ffi_headers cargo-build_tern_ffi)
add_dependencies(tern tern_ffi_headers)

target_compile_definitions(tern PRIVATE
    QT_NO_KEYWORDS
    QT_NO_CAST_FROM_ASCII
    TERN_VERSION="${PROJECT_VERSION}"
)
if(CMAKE_CXX_COMPILER_ID MATCHES "GNU|Clang")
    target_compile_options(tern PRIVATE -Wall -Wextra -Wpedantic)
endif()

include(GNUInstallDirs)
install(TARGETS tern RUNTIME DESTINATION ${CMAKE_INSTALL_BINDIR})
install(FILES fr.karlsen.Tern.desktop DESTINATION ${CMAKE_INSTALL_DATADIR}/applications)
install(FILES icons/fr.karlsen.Tern.svg DESTINATION ${CMAKE_INSTALL_DATADIR}/icons/hicolor/scalable/apps)
