//! Keep the standalone `olo-armada` AppImage compatible with glibc 2.39+.
//!
//! glibc 2.43 added new symbol versions for six `f32` math functions.
//! glibc 2.44 did the same for `f64` `cosh` and `sinh`. Linking the defaults
//! would keep Armada from starting on older systems such as Ubuntu 24.04.
//!
//! `apps/armada/build.rs` passes `-Wl,--wrap=NAME` on x86_64 GNU Linux only.
//! Each hidden `__wrap_NAME` trampoline below tail-jumps to the
//! `NAME@GLIBC_2.2.5` symbol that glibc keeps for older binaries.

#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
core::arch::global_asm!(
    r#"
.symver __olo_old_acosf, acosf@GLIBC_2.2.5
.pushsection .text.__wrap_acosf,"ax",@progbits
.globl __wrap_acosf
.hidden __wrap_acosf
.type __wrap_acosf, @function
__wrap_acosf:
    .cfi_startproc
    jmp __olo_old_acosf@PLT
    .cfi_endproc
.size __wrap_acosf, .-__wrap_acosf
.popsection

.symver __olo_old_acoshf, acoshf@GLIBC_2.2.5
.pushsection .text.__wrap_acoshf,"ax",@progbits
.globl __wrap_acoshf
.hidden __wrap_acoshf
.type __wrap_acoshf, @function
__wrap_acoshf:
    .cfi_startproc
    jmp __olo_old_acoshf@PLT
    .cfi_endproc
.size __wrap_acoshf, .-__wrap_acoshf
.popsection

.symver __olo_old_asinf, asinf@GLIBC_2.2.5
.pushsection .text.__wrap_asinf,"ax",@progbits
.globl __wrap_asinf
.hidden __wrap_asinf
.type __wrap_asinf, @function
__wrap_asinf:
    .cfi_startproc
    jmp __olo_old_asinf@PLT
    .cfi_endproc
.size __wrap_asinf, .-__wrap_asinf
.popsection

.symver __olo_old_atan2f, atan2f@GLIBC_2.2.5
.pushsection .text.__wrap_atan2f,"ax",@progbits
.globl __wrap_atan2f
.hidden __wrap_atan2f
.type __wrap_atan2f, @function
__wrap_atan2f:
    .cfi_startproc
    jmp __olo_old_atan2f@PLT
    .cfi_endproc
.size __wrap_atan2f, .-__wrap_atan2f
.popsection

.symver __olo_old_coshf, coshf@GLIBC_2.2.5
.pushsection .text.__wrap_coshf,"ax",@progbits
.globl __wrap_coshf
.hidden __wrap_coshf
.type __wrap_coshf, @function
__wrap_coshf:
    .cfi_startproc
    jmp __olo_old_coshf@PLT
    .cfi_endproc
.size __wrap_coshf, .-__wrap_coshf
.popsection

.symver __olo_old_sinhf, sinhf@GLIBC_2.2.5
.pushsection .text.__wrap_sinhf,"ax",@progbits
.globl __wrap_sinhf
.hidden __wrap_sinhf
.type __wrap_sinhf, @function
__wrap_sinhf:
    .cfi_startproc
    jmp __olo_old_sinhf@PLT
    .cfi_endproc
.size __wrap_sinhf, .-__wrap_sinhf
.popsection

.symver __olo_old_cosh, cosh@GLIBC_2.2.5
.pushsection .text.__wrap_cosh,"ax",@progbits
.globl __wrap_cosh
.hidden __wrap_cosh
.type __wrap_cosh, @function
__wrap_cosh:
    .cfi_startproc
    jmp __olo_old_cosh@PLT
    .cfi_endproc
.size __wrap_cosh, .-__wrap_cosh
.popsection

.symver __olo_old_sinh, sinh@GLIBC_2.2.5
.pushsection .text.__wrap_sinh,"ax",@progbits
.globl __wrap_sinh
.hidden __wrap_sinh
.type __wrap_sinh, @function
__wrap_sinh:
    .cfi_startproc
    jmp __olo_old_sinh@PLT
    .cfi_endproc
.size __wrap_sinh, .-__wrap_sinh
.popsection
"#,
    options(att_syntax)
);

#[cfg(test)]
mod tests {
    use std::hint::black_box;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    fn assert_close_f32(label: &str, got: f32, expected: f32) {
        let tol = (expected.abs() * 4.0 * f32::EPSILON).max(4.0 * f32::EPSILON);
        let diff = (got - expected).abs();
        assert!(
            diff <= tol,
            "{label}: got {got:?}, expected {expected:?} (diff {diff:?} > tol {tol:?})"
        );
    }

    #[test]
    fn wrapped_libm_f32_functions_return_expected_values() {
        use std::f32::consts::{FRAC_PI_2, FRAC_PI_3, FRAC_PI_4, FRAC_PI_6, PI};

        // acosf
        assert_close_f32("acos(1.0)", black_box(1.0_f32).acos(), 0.0);
        assert_close_f32("acos(0.5)", black_box(0.5_f32).acos(), FRAC_PI_3);
        assert_close_f32("acos(0.0)", black_box(0.0_f32).acos(), FRAC_PI_2);
        assert_close_f32("acos(-1.0)", black_box(-1.0_f32).acos(), PI);

        // acoshf
        assert_close_f32("acosh(1.0)", black_box(1.0_f32).acosh(), 0.0);
        assert_close_f32(
            "acosh(2.0)",
            black_box(2.0_f32).acosh(),
            (2.0_f64 + 3.0_f64.sqrt()).ln() as f32,
        );
        assert_close_f32(
            "acosh(10.0)",
            black_box(10.0_f32).acosh(),
            (10.0_f64 + 99.0_f64.sqrt()).ln() as f32,
        );

        // asinf
        assert_close_f32("asin(0.0)", black_box(0.0_f32).asin(), 0.0);
        assert_close_f32("asin(0.5)", black_box(0.5_f32).asin(), FRAC_PI_6);
        assert_close_f32("asin(-0.5)", black_box(-0.5_f32).asin(), -FRAC_PI_6);
        assert_close_f32("asin(1.0)", black_box(1.0_f32).asin(), FRAC_PI_2);

        // atan2f (covers all four quadrants and axes to catch swapped arguments)
        assert_close_f32(
            "atan2(1, 1)",
            black_box(1.0_f32).atan2(black_box(1.0_f32)),
            FRAC_PI_4,
        );
        assert_close_f32(
            "atan2(1, -1)",
            black_box(1.0_f32).atan2(black_box(-1.0_f32)),
            3.0 * FRAC_PI_4,
        );
        assert_close_f32(
            "atan2(-1, -1)",
            black_box(-1.0_f32).atan2(black_box(-1.0_f32)),
            -3.0 * FRAC_PI_4,
        );
        assert_close_f32(
            "atan2(0, -1)",
            black_box(0.0_f32).atan2(black_box(-1.0_f32)),
            PI,
        );
        assert_close_f32(
            "atan2(-1, 0)",
            black_box(-1.0_f32).atan2(black_box(0.0_f32)),
            -FRAC_PI_2,
        );

        // coshf
        let e = std::f64::consts::E;
        assert_close_f32("cosh(0.0)", black_box(0.0_f32).cosh(), 1.0);
        assert_close_f32(
            "cosh(1.0)",
            black_box(1.0_f32).cosh(),
            ((e + 1.0 / e) * 0.5) as f32,
        );
        assert_close_f32(
            "cosh(-2.0)",
            black_box(-2.0_f32).cosh(),
            ((2.0_f64.exp() + (-2.0_f64).exp()) * 0.5) as f32,
        );

        // sinhf
        assert_close_f32("sinh(0.0)", black_box(0.0_f32).sinh(), 0.0);
        assert_close_f32(
            "sinh(1.0)",
            black_box(1.0_f32).sinh(),
            ((e - 1.0 / e) * 0.5) as f32,
        );
        assert_close_f32(
            "sinh(-2.0)",
            black_box(-2.0_f32).sinh(),
            (((-2.0_f64).exp() - 2.0_f64.exp()) * 0.5) as f32,
        );
    }

    #[test]
    fn wrapped_libm_f64_functions_return_expected_values() {
        let x = black_box(-1.0_f64);
        let e = std::f64::consts::E;
        assert!((x.cosh() - (e + e.recip()) / 2.0).abs() <= 4.0 * f64::EPSILON);
        assert!((x.sinh() - (e.recip() - e) / 2.0).abs() <= 4.0 * f64::EPSILON);
    }

    fn floor_check_script() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/glibc-floor-check")
    }

    #[test]
    fn glibc_floor_check_accepts_within_floor_and_rejects_newer_symbols() {
        let script = floor_check_script();
        assert!(
            script.is_file(),
            "missing checker script at {}",
            script.display()
        );

        let dir = crate::test_dir::TestDir::new("glibc-floor-check");

        // 1. Symbols at or below GLIBC_2.39 pass, including single-digit minor
        //    (2.9 < 2.39 numerically) and non-glibc libraries (GLIBCXX_3.4.99).
        let ok_text = dir.join("ok.txt");
        std::fs::write(
            &ok_text,
            "\
DYNAMIC SYMBOL TABLE:
0000000000000000  w   DF *UND*\t0000000000000000 (GLIBC_2.39) pidfd_getpid
0000000000000000      DF *UND*\t0000000000000000 (GLIBC_2.38) __isoc23_sscanf
0000000000000000      DF *UND*\t0000000000000000 (GLIBC_2.9)  pipe2
0000000000000000      DF *UND*\t0000000000000000 (GLIBC_2.2.5) acosf
0000000000000000      DF *UND*\t0000000000000000 (GLIBCXX_3.4.99) _Znwm
0000000000000000      DF *UND*\t0000000000000000 (GCC_4.2.0)  _Unwind_Resume
0000000000001234 g    DF .text\t0000000000000010  GLIBC_2.99  defined_not_imported
",
        )
        .unwrap();

        let ok = Command::new("/usr/bin/python3")
            .args(["-I", script.to_str().unwrap(), "--text", ok_text.to_str().unwrap()])
            .output()
            .expect("run glibc-floor-check on ok sample");
        assert!(
            ok.status.success(),
            "expected exit 0 for within-floor symbols, got {:?}: {}",
            ok.status.code(),
            String::from_utf8_lossy(&ok.stderr)
        );

        // 2. Symbols above GLIBC_2.39 (including numeric 2.100 > 2.39) and
        //    GLIBC_PRIVATE fail with exit 3 and name every offending symbol.
        let bad_text = dir.join("bad.txt");
        std::fs::write(
            &bad_text,
            "\
DYNAMIC SYMBOL TABLE:
0000000000000000      DF *UND*\t0000000000000000 (GLIBC_2.2.5) strlen
0000000000000000      DF *UND*\t0000000000000000 (GLIBC_2.43) acosf
0000000000000000      DF *UND*\t0000000000000000 (GLIBC_2.43) atan2f
0000000000000000      DF *UND*\t0000000000000000 (GLIBC_2.100) future_sym
0000000000000000      DF *UND*\t0000000000000000 (GLIBC_PRIVATE) __internal_hook
",
        )
        .unwrap();

        let bad = Command::new("/usr/bin/python3")
            .args(["-I", script.to_str().unwrap(), "--text", bad_text.to_str().unwrap()])
            .output()
            .expect("run glibc-floor-check on above-floor sample");
        assert_eq!(
            bad.status.code(),
            Some(3),
            "expected exit 3 for above-floor symbols, stderr: {}",
            String::from_utf8_lossy(&bad.stderr)
        );
        let stderr = String::from_utf8_lossy(&bad.stderr);
        for expected in [
            "GLIBC_2.39",
            "acosf (GLIBC_2.43)",
            "atan2f (GLIBC_2.43)",
            "future_sym (GLIBC_2.100)",
            "__internal_hook (GLIBC_PRIVATE)",
        ] {
            assert!(
                stderr.contains(expected),
                "expected stderr to mention `{expected}`, got:\n{stderr}"
            );
        }
        assert!(
            !stderr.contains("strlen"),
            "within-floor symbol `strlen` should not be listed in stderr:\n{stderr}"
        );
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
    #[test]
    fn compiled_binary_meets_glibc_floor() {
        let script = floor_check_script();
        let exe = std::env::current_exe().expect("current_exe");
        let out = Command::new("/usr/bin/python3")
            .args(["-I", script.to_str().unwrap(), exe.to_str().unwrap()])
            .output()
            .expect("run glibc-floor-check on current_exe");
        assert!(
            out.status.success(),
            "current_exe ({}) exceeded glibc floor (exit {:?}):\n{}",
            exe.display(),
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
