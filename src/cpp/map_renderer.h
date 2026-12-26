#pragma once

#include <mln/actor/scheduler.hpp>
#include <mln/gfx/backend_scope.hpp>
#include <mln/gfx/headless_frontend.hpp>
#include <mln/gfx/renderer_backend.hpp>
#include <mln/map/map.hpp>
#include <mln/map/map_observer.hpp>
#include <mln/map/map_options.hpp>
#include <mln/storage/resource_options.hpp>
#include <mln/style/image.hpp>
#include <mln/style/layer.hpp>
#include <mln/style/source.hpp>
#include <mln/style/style.hpp>
#include <mln/util/image.hpp>
#include <mln/util/premultiply.hpp>
#include <mln/util/run_loop.hpp>
#include <mln/util/size.hpp>
#include <mln/util/tile_server_options.hpp>

#if defined(MLN_WEBGPU_IMPL_FFI)
#include <mln/webgpu/headless_backend.hpp>
#include <mln/webgpu/renderer_backend.hpp>
#include <mln/webgpu/texture2d.hpp>
#endif

#include "map_observer.h"
#include "rust/cxx.h"
#include "rust_log_observer.h"
#include "sources/sources.h"
#include <cassert>
#include <cstdint>
#include <memory>
#include <mutex>
#include <optional>
#include <stdexcept>
#include <vector>

#if (!defined(__APPLE__) || defined(MLN_DARWIN_USE_LIBUV)) && __has_include(<uv.h>)
#include <uv.h>
#elif !defined(__APPLE__) || defined(MLN_DARWIN_USE_LIBUV)
struct uv_loop_s;
using uv_loop_t = uv_loop_s;
enum uv_run_mode { UV_RUN_DEFAULT = 0, UV_RUN_ONCE, UV_RUN_NOWAIT };
extern "C" int uv_run(uv_loop_t *, uv_run_mode);
#endif

#if defined(__APPLE__)
// Stable libobjc ABI used by clang's @autoreleasepool codegen; the declarations
// live in a private SDK header, so declare them directly.
extern "C" void *objc_autoreleasePoolPush(void);
extern "C" void objc_autoreleasePoolPop(void *);
#endif

namespace mln {
namespace bridge {

// Drains Objective-C autoreleased objects created within the scope. MapLibre
// Native's Metal backend autoreleases MTLCommandBuffer instances (e.g. an
// upload pass acquires one per frame that is never committed); threads that
// drive rendering without an autorelease pool never release them, and once 64
// uncommitted buffers accumulate the command queue's semaphore blocks every
// later render forever. Apple's run loops drain a pool per turn — do the same
// around each run-loop turn and render submission here.
class AutoreleasePoolScope {
public:
#if defined(__APPLE__)
  AutoreleasePoolScope() : pool(objc_autoreleasePoolPush()) {}
  ~AutoreleasePoolScope() { objc_autoreleasePoolPop(pool); }
#else
  // No-op off Apple platforms. The special members are user-provided rather
  // than defaulted so the type is non-trivial: scope-guard locals that exist
  // only for their (here empty) RAII effect are then exempt from
  // -Wunused-variable, which -Werror would otherwise reject.
  AutoreleasePoolScope() {}
  ~AutoreleasePoolScope() {}
#endif
  AutoreleasePoolScope(const AutoreleasePoolScope &) = delete;
  AutoreleasePoolScope &operator=(const AutoreleasePoolScope &) = delete;

private:
#if defined(__APPLE__)
  void *pool;
#endif
};

struct Texture;
struct TextureView;

constexpr size_t BYTES_PER_PIXEL = 4; // rgba

struct BridgeImage;
class RenderRequest;
struct FfiCameraOptions;
struct LatLng;
struct LatLngBounds;
struct EdgeInsets;
namespace geojson {
class GeoJson;
}

inline mln::util::RunLoop &threadRunLoop() {
  // MapLibre Native's RunLoop is thread-affine. Keep one private loop per
  // renderer-owning thread and share it between renderers on that thread.
  thread_local mln::util::RunLoop loop(mln::util::RunLoop::Type::New);
  return loop;
}

inline void bindThreadRunLoop() {
  mln::Scheduler::SetCurrent(&threadRunLoop());
}

inline void currentThreadRunLoopTick() {
  // Tick can be driven through a Rust handle without constructing a renderer
  // first.
  AutoreleasePoolScope autoreleasePool;
  bindThreadRunLoop();
  threadRunLoop().runOnce();
}

// Blocks the calling thread, advancing the run loop until it is woken by
// pending work (e.g. a render or style-load completion), without busy-polling.
// The exact primitive differs by run-loop backend (see below).
inline void currentThreadRunLoopWait() {
  AutoreleasePoolScope autoreleasePool;
#if defined(__APPLE__) && !defined(MLN_DARWIN_USE_LIBUV)
  // Darwin's RunLoop is CoreFoundation-based, not libuv-based: run until a
  // completion callback calls currentThreadRunLoopStop(). (May process more
  // than one event before stopping.)
  bindThreadRunLoop();
  threadRunLoop().run();
#else
  // libuv backend: UV_RUN_ONCE blocks until at least one event is processed,
  // then returns. (mbgl's RunLoop::runOnce() is UV_RUN_NOWAIT, which would
  // busy-spin in a wait loop; UV_RUN_DEFAULT would instead wait for *all*
  // handles to drain, which hangs while network handles stay active.)
  bindThreadRunLoop();
  uv_run(static_cast<uv_loop_t *>(mln::util::RunLoop::getLoopHandle()),
         UV_RUN_ONCE);
#endif
}

inline void currentThreadRunLoopStop() {
#if defined(__APPLE__) && !defined(MLN_DARWIN_USE_LIBUV)
  threadRunLoop().stop();
#endif
}

// TODO: Remove this mutex once the upstream fix is released and `MLN_COMMIT` is
// bumped: https://github.com/maplibre/maplibre-native/pull/4332
#if MLN_RENDER_BACKEND_OPENGL
inline std::mutex &headlessDisplayMutex() {
  static std::mutex mutex;
  return mutex;
}
#endif

class MapRenderer {
public:
  explicit MapRenderer(mln::MapMode mapMode, mln::Size size, float pixelRatio,
                       const mln::ResourceOptions &resourceOptions)
      : mapObserverInstance(std::make_shared<MapObserver>()) {
    bindThreadRunLoop();
#if MLN_RENDER_BACKEND_OPENGL
    {
      // The GL display singleton is created lazily on the backend's first
      // activate(), so force activation here under the lock to serialize it.
      std::lock_guard<std::mutex> lock(headlessDisplayMutex());
      frontend = std::make_unique<mln::HeadlessFrontend>(size, pixelRatio);
      mln::gfx::BackendScope scope{*frontend->getBackend()};
    }
#else
    frontend = std::make_unique<mln::HeadlessFrontend>(size, pixelRatio);
#endif

    mln::MapOptions mapOptions;
    mapOptions.withMapMode(mapMode)
        .withSize(size)
        .withPixelRatio(pixelRatio)
        .withFastPFOREnabled(true);

    // The log observer is process-global; set the Rust bridge observer exactly
    // once so later renderer constructions don't overwrite it.
    static std::once_flag logObserverFlag;
    std::call_once(logObserverFlag, [] {
      mln::Log::setObserver(std::make_unique<mln::bridge::RustLogObserver>());
    });
    map = std::make_unique<mln::Map>(*frontend, *mapObserverInstance,
                                     mapOptions, resourceOptions);
  }
  ~MapRenderer() {
#if MLN_RENDER_BACKEND_OPENGL
    std::lock_guard<std::mutex> lock(headlessDisplayMutex());
    map.reset();
    frontend.reset();
#endif
  }

  std::shared_ptr<MapObserver> observer() { return mapObserverInstance; }

#if defined(MLN_WEBGPU_IMPL_FFI)
  std::shared_ptr<mln::webgpu::Texture2D> takeTexture() {
    auto backend = static_cast<mln::webgpu::HeadlessBackend *>(
        this->frontend->getBackend());
    auto ptr = std::static_pointer_cast<mln::webgpu::Texture2D>(
        backend->takeTexture());
    assert(ptr);
    return ptr;
  }
#endif

  void style_add_image(rust::Str id, rust::Slice<const unsigned char> data,
                       mln::Size size, float pixel_ratio,
                       bool signed_distance_field) {
    mln::PremultipliedImage image(size, data.data(), data.size());

    map->getStyle().addImage(std::make_unique<mln::style::Image>(
        std::string(id), std::move(image), pixel_ratio, signed_distance_field));
  }

  void style_remove_image(rust::Str id) {
    map->getStyle().removeImage(std::string(id));
  }

  // Sets a style `global-state` property (the GL-JS global-state the style's
  // expressions read). Typed setters avoid parsing JSON in C++; the string-list
  // form takes a comma-joined string (the option values are simple tokens).
  void style_set_global_state_string(rust::Str name, rust::Str value) {
    map->getStyle().setGlobalStateProperty(std::string(name),
                                           mln::Value(std::string(value)));
  }

  void style_set_global_state_bool(rust::Str name, bool value) {
    map->getStyle().setGlobalStateProperty(std::string(name),
                                           mln::Value(value));
  }

  void style_set_global_state_number(rust::Str name, double value) {
    map->getStyle().setGlobalStateProperty(std::string(name),
                                           mln::Value(value));
  }

  void style_set_global_state_null(rust::Str name) {
    map->getStyle().setGlobalStateProperty(std::string(name), mln::Value());
  }

  void style_set_global_state_string_list(rust::Str name,
                                          rust::Str comma_joined) {
    mapbox::base::ValueArray array;
    const std::string joined(comma_joined);
    std::size_t start = 0;
    while (start <= joined.size()) {
      const std::size_t comma = joined.find(',', start);
      const std::size_t end =
          (comma == std::string::npos) ? joined.size() : comma;
      if (end > start) {
        array.emplace_back(joined.substr(start, end - start));
      }
      if (comma == std::string::npos) {
        break;
      }
      start = comma + 1;
    }
    map->getStyle().setGlobalStateProperty(std::string(name),
                                           mln::Value(std::move(array)));
  }

  void style_add_source(std::unique_ptr<mln::style::Source> source) {
    map->getStyle().addSource(std::move(source));
  }

  std::unique_ptr<mln::bridge::style::sources::SourceHandle>
  style_get_source_mut(rust::Str id) {
    auto *source = map->getStyle().getSource(std::string(id));
    if (!source) {
      return nullptr;
    }
    return std::make_unique<mln::bridge::style::sources::SourceHandle>(source);
  }

  void style_remove_source(rust::Str id) {
    map->getStyle().removeSource(std::string(id));
  }

  void style_add_layer(std::unique_ptr<mln::style::Layer> layer,
                       rust::Str before_id) {
    // An empty before_id string means no before layer was specified.
    map->getStyle().addLayer(
        std::move(layer),
        before_id.empty() ? std::nullopt
                          : std::optional<std::string>{std::string(before_id)});
  }

  std::unique_ptr<mln::style::Layer> style_remove_layer(rust::Str id) {
    return map->getStyle().removeLayer(std::string(id));
  }

  void style_load_from_url(const rust::Str styleUrl) {
    map->getStyle().loadURL((std::string)styleUrl);
  }

  void style_load_from_json(const rust::Str styleJson) {
    map->getStyle().loadJSON((std::string)styleJson);
  }

  std::unique_ptr<BridgeImage> readStillImage() {
    auto image = frontend->readStillImage();
    auto unpremultipliedImage = mln::util::unpremultiply(std::move(image));
    return std::make_unique<BridgeImage>(std::move(unpremultipliedImage.data),
                                         unpremultipliedImage.size);
  }

  void render_once() {
    AutoreleasePoolScope autoreleasePool;
    frontend->renderOnce(*map);
  }

  std::unique_ptr<RenderRequest> submitRender();

  FfiCameraOptions cameraForLatLngBounds(const LatLngBounds &bounds,
                                         const EdgeInsets &padding,
                                         double bearing, double pitch);

  FfiCameraOptions cameraForLatLngs(rust::Slice<const LatLng> latLngs,
                                    const EdgeInsets &padding, double bearing,
                                    double pitch);

  FfiCameraOptions
  cameraForGeoJson(const mln::bridge::geojson::GeoJson &geojson,
                   const EdgeInsets &padding, double bearing, double pitch);

  void setSize(const mln::Size &size) {
    if (size.width == 0 || size.height == 0)
      return;
    frontend->setSize(size);
    map->setSize(size);
  }

  void setDebugFlags(mln::MapDebugOptions debugFlags) {
    map->setDebug(debugFlags);
  }

  void jumpTo(const FfiCameraOptions &cameraOptions);

  void moveBy(const mln::ScreenCoordinate &delta) { map->moveBy(delta); }

  void scaleBy(double scale, const mln::ScreenCoordinate &pos) {
    map->scaleBy(scale, pos);
  }

  void pitchBy(double pitch) { map->pitchBy(pitch); }

  void rotateBy(const mln::ScreenCoordinate &first,
                const mln::ScreenCoordinate &second) {
    map->rotateBy(first, second);
  }

// Set the wgpu device and queue required for rendering when using the wgpu ffi
// backend
#if defined(MLN_WEBGPU_IMPL_FFI)
  void setDeviceAndQueue(WGPUDevice device, WGPUQueue queue) {
    static_cast<mln::webgpu::RendererBackend *>(frontend->getBackend())
        ->setDevice(device);
    static_cast<mln::webgpu::RendererBackend *>(frontend->getBackend())
        ->setQueue(queue);
  }
#endif
public:
  // CXX bridge helpers below access these directly. Keep them alive here
  // because the frontend and observer are passed by reference to the map.
  std::unique_ptr<mln::HeadlessFrontend> frontend;
  std::shared_ptr<MapObserver> mapObserverInstance;
  std::unique_ptr<mln::Map> map;
};

class RenderRequest {
public:
  struct State {
    bool ready = false;
    std::exception_ptr error;
    std::unique_ptr<BridgeImage> image;
  };

  RenderRequest() : state(std::make_shared<State>()) {}

  ~RenderRequest() {
    // If the request is dropped before completion, drive the run loop here
    // while the borrowed renderer is still alive, so MapLibre Native returns to
    // an idle state before the next submitRender.
    while (!state->ready) {
      currentThreadRunLoopWait();
    }
  }

  std::shared_ptr<State> getState() const { return state; }

  bool isReady() const { return state->ready; }

  bool hasError() const { return static_cast<bool>(state->error); }

  rust::String errorMessage() const {
    if (!state->error) {
      return rust::String();
    }

    try {
      std::rethrow_exception(state->error);
    } catch (const std::exception &error) {
      return rust::String(error.what());
    } catch (...) {
      return rust::String("Unknown render error");
    }
  }

  std::unique_ptr<BridgeImage> takeImage() {
    assert(state->ready);
    assert(!state->error);
    assert(state->image);
    assert(!taken);
    taken = true;
    return std::move(state->image);
  }

private:
  std::shared_ptr<State> state;
  bool taken = false;
};

inline std::unique_ptr<RenderRequest> MapRenderer::submitRender() {
  AutoreleasePoolScope autoreleasePool;
  auto request = std::make_unique<RenderRequest>();
  auto state = request->getState();

  map->renderStill([this, state](const std::exception_ptr &error) {
    state->error = error;
    if (!error) {
      state->image = readStillImage();
    }
    state->ready = true;
#if defined(__APPLE__) && !defined(MLN_DARWIN_USE_LIBUV)
    // Wake a thread blocked in currentThreadRunLoopWait() (Darwin non-libuv).
    currentThreadRunLoopStop();
#endif
  });

  return request;
}

inline std::unique_ptr<MapRenderer>
MapRenderer_new(mln::MapMode mapMode, uint32_t width, uint32_t height,
                float pixelRatio, const mln::ResourceOptions &resourceOptions) {
  mln::Size size = {width, height};
  return std::make_unique<MapRenderer>(mapMode, size, pixelRatio,
                                       resourceOptions);
}

struct BridgeImage {
public:
  BridgeImage(std::unique_ptr<uint8_t[]> data, mln::Size size)
      : mSize(size), mData(std::move(data)) {}

  const uint8_t *get() const { return mData.get(); }

  size_t bufferLength() const {
    const size_t pixelCount = mSize.width * mSize.height;
    return pixelCount * BYTES_PER_PIXEL;
  }

  mln::Size size() const { return mSize; }

private:
  mln::Size mSize;
  std::unique_ptr<uint8_t[]> mData;
};

} // namespace bridge
} // namespace mln
