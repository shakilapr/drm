cmake_minimum_required(VERSION 3.16)
project(rmw_drm_cpp CXX)

set(CMAKE_CXX_STANDARD 17)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_POSITION_INDEPENDENT_CODE ON)

find_package(rmw REQUIRED)
find_package(rosidl_runtime_c REQUIRED)
find_package(rcutils REQUIRED)
find_package(fastcdr REQUIRED)
find_library(DRM_FFI drm_ffi HINTS "${CMAKE_CURRENT_SOURCE_DIR}/../../../target/release")
if(NOT DRM_FFI)
  message(FATAL_ERROR "libdrm_ffi not found; cargo build --release -p drm-ffi")
endif()

add_library(rmw_drm_cpp SHARED src/rmw_drm_cpp.cpp)
find_path(FASTCDR_INCLUDE_DIR fastcdr/Cdr.h HINTS "$ENV{AMENT_PREFIX_PATH}/include/fastcdr" "/opt/ros/jazzy/include/fastcdr")
message(STATUS "fastcdr include: ${FASTCDR_INCLUDE_DIR}")
target_include_directories(rmw_drm_cpp PRIVATE
  ${FASTCDR_INCLUDE_DIR}
  ${fastcdr_INCLUDE_DIR}
  "$ENV{AMENT_PREFIX_PATH}/include/rosidl_typesupport_fastrtps_cpp"
  "$ENV{AMENT_PREFIX_PATH}/include/rosidl_runtime_c"
  "$ENV{AMENT_PREFIX_PATH}/include/rcutils"
  "$ENV{AMENT_PREFIX_PATH}/include/rmw"
  "/opt/ros/jazzy/include/rosidl_typesupport_fastrtps_cpp"
  "/opt/ros/jazzy/include/rosidl_runtime_c"
  "/opt/ros/jazzy/include/rcutils"
  "/opt/ros/jazzy/include/rmw"
  "${CMAKE_CURRENT_SOURCE_DIR}/../../../bindings/c/include"
  ${fastcdr_INCLUDE_DIRS}
  ${rcutils_INCLUDE_DIRS}
  ${rosidl_runtime_c_INCLUDE_DIRS}
  ${rmw_INCLUDE_DIRS})
target_link_libraries(rmw_drm_cpp PRIVATE
  rmw::rmw
  ${rosidl_runtime_c_LIBRARIES}
  fastcdr
  ${rcutils_LIBRARIES}
  ${DRM_FFI})

install(TARGETS rmw_drm_cpp LIBRARY DESTINATION lib)
