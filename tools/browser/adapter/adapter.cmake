# Included in Ladybird's UI directory. Keep its resources, sandboxed
# helpers, generated endpoints and Skia link checks.
# The Hub handshake must change even when a developer rebuilds with Ninja.
set(olo_hub "${LADYBIRD_SOURCE_DIR}/Services/Hub")
set(olo_pins "${OLO_ADAPTER}/../revisions")
set_property(DIRECTORY APPEND PROPERTY CMAKE_CONFIGURE_DEPENDS
    "${olo_pins}" "${olo_hub}/HubClient.ipc" "${olo_hub}/HubServer.ipc")
file(READ "${olo_hub}/HubClient.ipc" olo_client)
file(READ "${olo_hub}/HubServer.ipc" olo_server)
string(SHA256 olo_protocol "${olo_client}${olo_server}")
file(STRINGS "${olo_pins}" olo_expected REGEX "^HUB_SHA256=")
if(NOT olo_expected STREQUAL "HUB_SHA256=${olo_protocol}")
    message(FATAL_ERROR "Review the Hub protocol before building this adapter")
endif()

pkg_check_modules(OLO_DAV1D REQUIRED IMPORTED_TARGET dav1d)
target_sources(LibMediaCodecs PRIVATE "${OLO_ADAPTER}/AV1.cpp")
target_link_libraries(LibMediaCodecs PRIVATE PkgConfig::OLO_DAV1D)

add_library(ladybird SHARED "${OLO_ADAPTER}/Adapter.cpp")
add_dependencies(ladybird hubipc)
target_link_libraries(ladybird PRIVATE LibFileSystem LibUnicode)
# The native builder and packager can be different machines. Identify
# the adapter and backports independently of build paths and timestamps.
get_filename_component(olo_browser "${OLO_ADAPTER}" DIRECTORY)
file(GLOB olo_inputs LIST_DIRECTORIES false RELATIVE "${olo_browser}" CONFIGURE_DEPENDS
    "${OLO_ADAPTER}/*" "${olo_browser}/patches/*.patch" "${olo_browser}/patches/*.diff")
set(olo_manifest "")
foreach(olo_source IN LISTS olo_inputs)
    set_property(DIRECTORY APPEND PROPERTY CMAKE_CONFIGURE_DEPENDS "${olo_browser}/${olo_source}")
    file(SHA256 "${olo_browser}/${olo_source}" digest)
    string(APPEND olo_manifest "${digest}  ${olo_source}\n")
endforeach()
string(SHA256 olo_adapter_sha256 "${olo_manifest}")
target_compile_definitions(ladybird PRIVATE
    OLO_ADAPTER_SHA256="${olo_adapter_sha256}"
    OLO_LADYBIRD_REVISION="${OLO_LADYBIRD_REVISION}"
    OLO_HUB_SHA256="${olo_protocol}")
create_ladybird_bundle(ladybird)
set_target_properties(ladybird PROPERTIES OUTPUT_NAME olo-ladybird)
set(olo_events "${CMAKE_CURRENT_BINARY_DIR}/HubEvents.inc")
add_custom_command(
    OUTPUT "${olo_events}"
    COMMAND "${Python3_EXECUTABLE}" "${OLO_ADAPTER}/events.py"
        "${LADYBIRD_SOURCE_DIR}/Services/Hub/HubClient.ipc" "${olo_events}"
    DEPENDS "${OLO_ADAPTER}/events.py" "${LADYBIRD_SOURCE_DIR}/Services/Hub/HubClient.ipc"
    VERBATIM)
target_sources(ladybird PRIVATE "${olo_events}")

# Keep the media tests available when the rest of Ladybird's tests are off.
if (NOT BUILD_TESTING)
    add_subdirectory("${LADYBIRD_SOURCE_DIR}/Tests/LibMedia" "${CMAKE_CURRENT_BINARY_DIR}/BrowserMedia" EXCLUDE_FROM_ALL)
    add_subdirectory("${LADYBIRD_SOURCE_DIR}/Tests/AudioServer" "${CMAKE_CURRENT_BINARY_DIR}/BrowserAudio" EXCLUDE_FROM_ALL)
endif()
