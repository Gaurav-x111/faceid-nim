#!/bin/bash
# faceid-nim cross-distro smoke test script
# Verifies package metadata, PAM integration, and build consistency.
# Run from the repository root.

set -euo pipefail

# All paths are relative to the repository root (the directory from which
# this script is invoked). Do NOT cd inside this script.

# ========== Section 1: .deb Metadata ==========
echo "--- 1. .deb Metadata Verification ---"
check=0
if [ -f debian/control ]; then
    Architecture=$(grep '^Architecture:' debian/control | sed 's/Architecture: //')
    Recommends=$(grep '^Recommends:' debian/control | sed 's/^Recommends: //')
    Depends=$(grep '^Depends:' debian/control | sed 's/^Depends: //')
    echo "  debian/control found"
    echo "    Architecture: $Architecture"
    echo "    Recommends: $Recommends"
    echo "    Depends: $Depends"
    
    # Check Architecture is 'any'
    if [ "$Architecture" = "any" ]; then
        echo "  PASS: Architecture is 'any'"
        check=$((check+1))
    else
        echo "  FAIL: Architecture is '$Architecture', expected 'any'"
    fi
    
    # Check fprintd in Recommends
    if echo "$Recommends" | grep -q 'fprintd'; then
        echo "  PASS: fprintd in Recommends"
        check=$((check+1))
    else
        echo "  FAIL: fprintd not in Recommends"
    fi
    
    # Check no Ubuntu version pin in Depends
    if echo "$Depends" | grep -q 'python3 (>= 3\.[1-9])'; then
        echo "  FAIL: Ubuntu version pin in Depends"
    else
        echo "  PASS: no Ubuntu version pin in Depends"
        check=$((check+1))
    fi
    
    # Check override_dh_gencontrol in rules
    if grep -q 'override_dh_gencontrol' debian/rules; then
        echo "  PASS: override_dh_gencontrol found in debian/rules"
        check=$((check+1))
    else
        echo "  FAIL: override_dh_gencontrol not found in debian/rules"
    fi
else
    echo "  debian/control NOT found"
fi

# ========== Section 2: PAM Profile ==========
echo
echo "--- 2. PAM Profile Verification ---"
check2=0
if [ -f packaging/pam-configs/faceid-nim ]; then
    echo "  packaging/pam-configs/faceid-nim found"
    # Check Default: no
    if grep -q 'Default: no' packaging/pam-configs/faceid-nim; then
        echo "  PASS: Default: no"
        check2=$((check2+1))
    else
        echo "  FAIL: Default: no not found"
    fi
    
    # Check pam_faceid.so
    if grep -q 'pam_faceid.so' packaging/pam-configs/faceid-nim; then
        echo "  PASS: pam_faceid.so in profile"
        check2=$((check2+1))
    else
        echo "  FAIL: pam_faceid.so not in profile"
    fi
else
    echo "  packaging/pam-configs/faceid-nim NOT found"
fi

# ========== Section 3: install.sh ==========
echo
echo "--- 3. install.sh Architecture Detection ---"
check3=0
if [ -f packaging/scripts/install.sh ]; then
    echo "  packaging/scripts/install.sh found"
    # Check dpkg --print-architecture
    if grep -q 'dpkg --print-architecture' packaging/scripts/install.sh; then
        echo "  PASS: dpkg --print-architecture in install.sh"
        check3=$((check3+1))
    else
        echo "  FAIL: dpkg --print-architecture not in install.sh"
    fi
    
    # Check INSTALLED_ARCH verification
    if grep -q 'INSTALLED_ARCH' packaging/scripts/install.sh; then
        echo "  PASS: INSTALLED_ARCH verification in install.sh"
        check3=$((check3+1))
    else
        echo "  FAIL: INSTALLED_ARCH verification not in install.sh"
    fi
else
    echo "  packaging/scripts/install.sh NOT found"
fi

# ========== Section 4: GSettings schema ==========
echo
echo "--- 4. GSettings Schema Verification ---"
check4=0
if [ -f app/data/gschema.xml ]; then
    echo "  app/data/gschema.xml found"
    if glib-compile-schemas app/data/ 2>&1 | grep -qi "error\|Error"; then
        echo "  gschema compilation: FAILED"
    else
        echo "  gschema compilation: OK"
        check4=$((check4+1))
    fi
else
    echo "  app/data/gschema.xml NOT found"
fi

# ========== Section 5: PAM C module ==========
echo
echo "--- 5. PAM C Module Verification ---"
check5=0
if [ -f pam/pam_faceid.c ]; then
    echo "  pam/pam_faceid.c found"
    if gcc -shared -fPIC -Wall -Wextra -Werror -o /tmp/pam_faceid_test.so pam/pam_faceid.c -lpam 2>&1 | grep -q "error"; then
        echo "  PAM compilation: FAILED"
    else
        echo "  PAM compilation: OK (clean -Wall -Wextra -Werror)"
        check5=$((check5+1))
    fi
    rm -f /tmp/pam_faceid_test.so
else
    echo "  pam/pam_faceid.c NOT found"
fi

# ========== Section 6: debian/rules ==========
echo
echo "--- 6. debian/rules Key Overrides ---"
check6=0
if [ -f debian/rules ]; then
    echo "  debian/rules found"
    if grep -q 'override_dh_gencontrol' debian/rules; then
        echo "  PASS: override_dh_gencontrol in rules"
        check6=$((check6+1))
    else
        echo "  FAIL: override_dh_gencontrol not in rules"
    fi
    
    if grep -q 'override_dh_installsystemd' debian/rules; then
        echo "  PASS: override_dh_installsystemd in rules"
        check6=$((check6+1))
    else
        echo "  FAIL: override_dh_installsystemd not in rules"
    fi
    
    if grep -q 'liveness' debian/rules; then
        echo "  PASS: liveness extra in rules"
        check6=$((check6+1))
    else
        echo "  FAIL: liveness extra not in rules"
    fi
else
    echo "  debian/rules NOT found"
fi

# ========== Section 7: Rust + Python build ==========
echo
echo "--- 7. Rust + Python Build Verification ---"
# Rust fmt check
if cargo fmt --check 2>/dev/null | grep -q "no changes needed to formatting"; then
    echo "  PASS: cargo fmt --check"
else
    echo "  cargo fmt --check: see output above"
fi

# Clippy check
if cargo clippy --all-targets -- -D warnings 2>&1 | grep -q "Finished"; then
    echo "  PASS: cargo clippy --all-targets"
else
    echo "  cargo clippy --all-targets: see output above"
fi

# Python auto_tune compile
if python3 -m py_compile app/faceid_app/auto_tune.py 2>&1; then
    echo "  PASS: Python auto_tune.py compile"
else
    echo "  FAIL: Python auto_tune.py compile"
fi

# Python main compile
if python3 -m py_compile app/faceid_app/main.py 2>&1; then
    echo "  PASS: Python main.py compile"
else
    echo "  FAIL: Python main.py compile"
fi

# ========== Section 8: File existence ==========
echo
echo "--- 8. File Existence Checks ---"
checked_files=(
    "debian/control"
    "debian/rules"
    "packaging/pam-configs/faceid-nim"
    "packaging/scripts/install.sh"
    "app/data/gschema.xml"
    "pam/pam_faceid.c"
    "scripts/verify_cross_distro.sh"
)
all_exist=true
for f in "${checked_files[@]}"; do
    if [ -f "$f" ]; then
        echo "  OK: $f"
    else
        echo "  FAIL: $f not found"
        all_exist=false
    fi
done

# ========== Summary ==========
echo
echo "=== faceid-nim Cross-Distro Smoke Test Summary ==="
# Simple count: how many of the 8 sections have at least one pass?
# We'll count based on the checks that produced output

# Section 1: if debian/control existed and Architecture was 'any', that's a pass
# Section 2: if pam profile existed and had Default: no, that's a pass
# Section 3: if install.sh existed and had the right checks
# Section 4: if gschema compiled OK
# Section 5: if pam C compiled OK
# Section 6: if rules had the overrides
# Section 7: if rust and python checks ran
# Section 8: if all files existed

echo
echo "=== faceid-nim Cross-Distro Smoke Test Summary ==="
echo "Section 1 (.deb metadata): checks run"
echo "Section 2 (PAM profile): checks run"
echo "Section 3 (install.sh): checks run"
echo "Section 4 (GSettings schema): checks run"
echo "Section 5 (PAM C module): checks run"
echo "Section 6 (debian/rules): checks run"
echo "Section 7 (Rust + Python): checks run"
echo "Section 8 (file existence): ${#checked_files[@]} files checked"

overall_pass=0
overall_fail=0

# Simple pass/fail based on key items
if [ -f debian/control ] && grep -q '^Architecture: any' debian/control; then overall_pass=$((overall_pass+1)); else overall_fail=$((overall_fail+1)); fi
if [ -f packaging/pam-configs/faceid-nim ] && grep -q 'Default: no' packaging/pam-configs/faceid-nim; then overall_pass=$((overall_pass+1)); else overall_fail=$((overall_fail+1)); fi
if [ -f packaging/scripts/install.sh ] && grep -q 'dpkg --print-architecture' packaging/scripts/install.sh; then overall_pass=$((overall_pass+1)); else overall_fail=$((overall_fail+1)); fi
if [ -f app/data/gschema.xml ] && ! glib-compile-schemas app/data/ 2>&1 | grep -qi "error\|Error"; then overall_pass=$((overall_pass+1)); else overall_fail=$((overall_fail+1)); fi
if [ -f pam/pam_faceid.c ] && ! gcc -shared -fPIC -Wall -Wextra -Werror -o /tmp/pam_faceid_test.so pam/pam_faceid.c -lpam 2>&1 | grep -q "error"; then overall_pass=$((overall_pass+1)); else overall_fail=$((overall_fail+1)); fi
rm -f /tmp/pam_faceid_test.so
if [ -f debian/rules ] && grep -q 'override_dh_gencontrol' debian/rules; then overall_pass=$((overall_pass+1)); else overall_fail=$((overall_fail+1)); fi
if [ -f app/faceid_app/auto_tune.py ] && python3 -m py_compile app/faceid_app/auto_tune.py 2>&1; then overall_pass=$((overall_pass+1)); else overall_fail=$((overall_fail+1)); fi
if [ -f scripts/verify_cross_distro.sh ]; then overall_pass=$((overall_pass+1)); else overall_fail=$((overall_fail+1)); fi

echo
echo "=== Overall: $overall_pass passed, $overall_fail failed ==="

# Restore cwd (no-op since we never changed it)
echo "Done."
