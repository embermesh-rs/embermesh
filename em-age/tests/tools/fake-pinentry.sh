#!/bin/bash
# A stand-in pinentry for the interop tests: rage reads passphrases through pinentry
# (PINENTRY_PROGRAM), and this answers every GETPIN with $EM_AGE_TEST_PASS. Test use only.
# The passphrase must not contain '%', CR or LF (Assuan would need them percent-encoded).
echo "OK fake pinentry"
while IFS= read -r line; do
    case "$line" in
        GETPIN*)
            printf 'D %s\n' "$EM_AGE_TEST_PASS"
            echo "OK"
            ;;
        BYE*)
            echo "OK"
            exit 0
            ;;
        *)
            echo "OK"
            ;;
    esac
done
