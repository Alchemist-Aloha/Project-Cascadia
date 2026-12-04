# The patch stack is tied to the upstream source release, not uname's suffix.
KERNEL_TAG=v7.3.7

kernel_source_tag() {
    [ -f "$1/Makefile" ] || return 1
    awk -F ' = ' '
        /^VERSION = / { major = $2 }
        /^PATCHLEVEL = / { minor = $2 }
        /^SUBLEVEL = / { patch = $2 }
        /^EXTRAVERSION = / { extra = $2 }
        END {
            if (major == "" || minor == "" || patch == "") exit 1
            print "v" major "." minor "." patch extra
        }
    ' "$1/Makefile"
}

check_kernel_source() {
    local actual
    if ! actual=$(kernel_source_tag "$1"); then
        printf 'error: %s does not look like a Linux source tree\n' "$1" >&2
        return 1
    fi
    if [ "$actual" != "$KERNEL_TAG" ]; then
        printf 'error: %s is %s; this patch stack requires %s\n' "$1" "$actual" "$KERNEL_TAG" >&2
        return 1
    fi
}
