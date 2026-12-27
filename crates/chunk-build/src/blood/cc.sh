#!/bin/sh
# The C compiler Blood uses for a release. Clang compiles, but Zig links, because it brings the C library of every
# platform; the glibc named here is older than the one in the image that runs the app.
for argument; do
    case "$argument" in
    -c | --version | -v) exec "$CHUNK_CLANG" "$@" ;;
    esac
done
for argument; do
    shift
    case "$argument" in
    --target=*)
        target=${argument#--target=}
        set -- "$@" "--target=${target%%-*}-linux-gnu.2.34"
        ;;
    # Zig doesn't know these. They only make the file smaller and end the scope of --as-needed.
    -Wl,-z,*pack-relative-relocs | -Wl,--push-state | -Wl,--pop-state) ;;
    *) set -- "$@" "$argument" ;;
    esac
done
exec "$CHUNK_ZIG" cc "$@"
