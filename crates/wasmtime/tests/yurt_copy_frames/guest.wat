;; The output of
;;
;;     wasm-opt --version # 132
;;     wasm-opt -g --asyncify --pass-arg=asyncify-imports@host.pause,host.next \
;;       -O1 --one-caller-inline-max-function-size=0 \
;;       --always-inline-max-function-size=0
;;     yurt-asyncify-recipes --imports host.pause,host.next
;;
;; for this module. The block with the unreachable call in `$leaf` was put there
;; by hand between the two steps: it counts for the numbers of the calls.
;;
;; (module
;;   (type $step (func (param i32) (result i32)))
;;   (import "host" "pause" (func $pause (type $step)))
;;   (import "host" "next" (func $next (type $step)))
;;   (memory (export "memory") 1)
;;   (table (export "table") 3 3 funcref)
;;   (elem (i32.const 0) $leaf $plain)
;;   (global $depth (export "depth") (mut i32) (i32.const 0))
;;
;;   ;; Suspends with a value of each type to save.
;;   (func $leaf (export "leaf") (type $step) (local $l i64) (local $f f32) (local $d f64)
;;     (local.set $l (i64.mul (i64.extend_i32_u (local.get 0)) (i64.const 0x100000001)))
;;     (local.set $f (f32.convert_i32_s (local.get 0)))
;;     (local.set $d (f64.mul (f64.convert_i32_s (local.get 0)) (f64.const 0.5)))
;;     (i32.add
;;       (call $pause (local.get 0))
;;       (i32.add
;;         (i32.wrap_i64 (i64.shr_u (local.get $l) (i64.const 32)))
;;         (i32.add
;;           (i32.trunc_f32_s (local.get $f))
;;           (i32.trunc_f64_s (f64.mul (local.get $d) (f64.const 4)))))))
;;
;;   ;; Does not suspend.
;;   (func $plain (export "plain") (type $step)
;;     (i32.store (i32.const 8) (i32.add (i32.load (i32.const 8)) (i32.const 1)))
;;     (i32.sub (local.get 0) (i32.const 1)))
;;
;;   (func $direct (export "direct") (type $step)
;;     (i32.xor (call $leaf (i32.add (local.get 0) (i32.const 1))) (local.get 0)))
;;
;;   (func $indirect (export "indirect") (type $step)
;;     (i32.xor
;;       (call_indirect (type $step) (i32.add (local.get 0) (i32.const 2)) (i32.load (i32.const 4)))
;;       (local.get 0)))
;;
;;   (func $imported (export "imported") (type $step)
;;     (i32.xor (call $next (i32.add (local.get 0) (i32.const 3))) (local.get 0)))
;;
;;   ;; Calls all of them.
;;   (func $run (export "run") (type $step) (local $sum i32)
;;     (local.set $sum (call $direct (local.get 0)))
;;     (local.set $sum (i32.add (local.get $sum) (call $indirect (local.get 0))))
;;     (local.set $sum (i32.add (local.get $sum) (call $imported (local.get 0))))
;;     (i32.add (local.get $sum) (call $plain (local.get 0))))
;;
;;   ;; Divides by zero after the pause.
;;   (func $trap (export "trap") (type $step)
;;     (i32.div_s (i32.const 7) (i32.sub (call $pause (local.get 0)) (local.get 0))))
;; )

(module
  (type $step (;0;) (func (param i32) (result i32)))
  (type (;1;) (func (param i32)))
  (type (;2;) (func))
  (type (;3;) (func (result i32)))
  (import "host" "pause" (func $pause (;0;) (type $step)))
  (import "host" "next" (func $next (;1;) (type $step)))
  (table (;0;) 3 3 funcref)
  (memory (;0;) 1)
  (global $depth (;0;) (mut i32) i32.const 0)
  (global (;1;) (mut i32) i32.const 0)
  (global (;2;) (mut i32) i32.const 0)
  (export "memory" (memory 0))
  (export "table" (table 0))
  (export "depth" (global $depth))
  (export "leaf" (func $leaf))
  (export "plain" (func $plain))
  (export "direct" (func $direct))
  (export "indirect" (func $indirect))
  (export "imported" (func $imported))
  (export "run" (func $run))
  (export "trap" (func $trap))
  (export "asyncify_start_unwind" (func 9))
  (export "asyncify_stop_unwind" (func 10))
  (export "asyncify_start_rewind" (func 11))
  (export "asyncify_stop_rewind" (func 10))
  (export "asyncify_get_state" (func 12))
  (elem (;0;) (i32.const 0) func $leaf $plain)
  (func $leaf (;2;) (type $step) (param i32) (result i32)
    (local i32 i32 f64 i64)
    global.get 1
    i32.const 2
    i32.eq
    if ;; label = @1
      global.get 2
      global.get 2
      i32.load
      i32.const 24
      i32.sub
      i32.store
      global.get 2
      i32.load
      local.tee 2
      i32.load
      local.set 0
      local.get 2
      i64.load offset=4 align=4
      local.set 4
      local.get 2
      f64.load offset=12 align=4
      local.set 3
      local.get 2
      i32.load offset=20
      local.set 2
    end
    block (result i32) ;; label = @1
      global.get 1
      i32.const 2
      i32.eq
      if ;; label = @2
        global.get 2
        global.get 2
        i32.load
        i32.const 4
        i32.sub
        i32.store
        global.get 2
        i32.load
        i32.load
        local.set 1
      end
      global.get 1
      i32.eqz
      if ;; label = @2
        local.get 0
        i64.extend_i32_u
        local.set 4
        local.get 0
        f64.convert_i32_s
        local.set 3
      end
      global.get 1
      i32.eqz
      local.get 1
      i32.eqz
      i32.or
      if ;; label = @2
        block ;; label = @3
          br 0 (;@3;)
          local.get 0
          call $plain
          drop
        end
        local.get 0
        call $pause
        local.set 1
        i32.const 0
        global.get 1
        i32.const 1
        i32.eq
        br_if 1 (;@1;)
        drop
        local.get 1
        local.set 2
      end
      global.get 1
      i32.eqz
      if ;; label = @2
        local.get 2
        local.get 4
        i64.const 4294967297
        i64.mul
        i64.const 32
        i64.shr_u
        i32.wrap_i64
        local.get 0
        f32.convert_i32_s
        i32.trunc_f32_s
        local.get 3
        f64.const 0x1p-1 (;=0.5;)
        f64.mul
        f64.const 0x1p+2 (;=4;)
        f64.mul
        i32.trunc_f64_s
        i32.add
        i32.add
        i32.add
        return
      end
      unreachable
    end
    local.set 1
    global.get 2
    i32.load
    local.get 1
    i32.store
    global.get 2
    global.get 2
    i32.load
    i32.const 4
    i32.add
    i32.store
    global.get 2
    i32.load
    local.tee 1
    local.get 0
    i32.store
    local.get 1
    local.get 4
    i64.store offset=4 align=4
    local.get 1
    local.get 3
    f64.store offset=12 align=4
    local.get 1
    local.get 2
    i32.store offset=20
    global.get 2
    global.get 2
    i32.load
    i32.const 24
    i32.add
    i32.store
    i32.const 0
  )
  (func $plain (;3;) (type $step) (param i32) (result i32)
    i32.const 8
    i32.const 8
    i32.load
    i32.const 1
    i32.add
    i32.store
    local.get 0
    i32.const 1
    i32.sub
  )
  (func $direct (;4;) (type $step) (param i32) (result i32)
    (local i32 i32)
    block (result i32) ;; label = @1
      global.get 1
      i32.const 2
      i32.eq
      if (result i32) ;; label = @2
        global.get 2
        global.get 2
        i32.load
        i32.const 8
        i32.sub
        i32.store
        global.get 2
        i32.load
        local.tee 1
        i32.load
        local.set 0
        local.get 1
        i32.load offset=4
      else
        local.get 1
      end
      local.get 0
      i32.const 1
      i32.add
      global.get 1
      select
      local.set 1
      global.get 1
      i32.eqz
      global.get 1
      i32.const 2
      i32.eq
      if (result i32) ;; label = @2
        global.get 2
        global.get 2
        i32.load
        i32.const 4
        i32.sub
        i32.store
        global.get 2
        i32.load
        i32.load
      else
        local.get 2
      end
      i32.eqz
      i32.or
      if ;; label = @2
        local.get 1
        call $leaf
        local.set 2
        i32.const 0
        global.get 1
        i32.const 1
        i32.eq
        br_if 1 (;@1;)
        drop
        local.get 2
        local.set 1
      end
      global.get 1
      i32.eqz
      if ;; label = @2
        local.get 0
        local.get 1
        i32.xor
        return
      end
      unreachable
    end
    local.set 2
    global.get 2
    i32.load
    local.get 2
    i32.store
    global.get 2
    global.get 2
    i32.load
    i32.const 4
    i32.add
    i32.store
    global.get 2
    i32.load
    local.tee 2
    local.get 0
    i32.store
    local.get 2
    local.get 1
    i32.store offset=4
    global.get 2
    global.get 2
    i32.load
    i32.const 8
    i32.add
    i32.store
    i32.const 0
  )
  (func $indirect (;5;) (type $step) (param i32) (result i32)
    (local i32 i32 i32)
    global.get 1
    i32.const 2
    i32.eq
    if ;; label = @1
      global.get 2
      global.get 2
      i32.load
      i32.const 12
      i32.sub
      i32.store
      global.get 2
      i32.load
      local.tee 2
      i32.load
      local.set 0
      local.get 2
      i32.load offset=4
      local.set 3
      local.get 2
      i32.load offset=8
      local.set 2
    end
    block (result i32) ;; label = @1
      global.get 1
      i32.const 2
      i32.eq
      if ;; label = @2
        global.get 2
        global.get 2
        i32.load
        i32.const 4
        i32.sub
        i32.store
        global.get 2
        i32.load
        i32.load
        local.set 1
      end
      global.get 1
      i32.eqz
      if ;; label = @2
        i32.const 4
        i32.load
        local.set 2
        local.get 0
        i32.const 2
        i32.add
        local.set 3
      end
      global.get 1
      i32.eqz
      local.get 1
      i32.eqz
      i32.or
      if ;; label = @2
        local.get 3
        local.get 2
        call_indirect (type $step)
        local.set 1
        i32.const 0
        global.get 1
        i32.const 1
        i32.eq
        br_if 1 (;@1;)
        drop
        local.get 1
        local.set 3
      end
      global.get 1
      i32.eqz
      if ;; label = @2
        local.get 0
        local.get 3
        i32.xor
        return
      end
      unreachable
    end
    local.set 1
    global.get 2
    i32.load
    local.get 1
    i32.store
    global.get 2
    global.get 2
    i32.load
    i32.const 4
    i32.add
    i32.store
    global.get 2
    i32.load
    local.tee 1
    local.get 0
    i32.store
    local.get 1
    local.get 3
    i32.store offset=4
    local.get 1
    local.get 2
    i32.store offset=8
    global.get 2
    global.get 2
    i32.load
    i32.const 12
    i32.add
    i32.store
    i32.const 0
  )
  (func $imported (;6;) (type $step) (param i32) (result i32)
    (local i32 i32)
    block (result i32) ;; label = @1
      global.get 1
      i32.const 2
      i32.eq
      if (result i32) ;; label = @2
        global.get 2
        global.get 2
        i32.load
        i32.const 8
        i32.sub
        i32.store
        global.get 2
        i32.load
        local.tee 1
        i32.load
        local.set 0
        local.get 1
        i32.load offset=4
      else
        local.get 1
      end
      local.get 0
      i32.const 3
      i32.add
      global.get 1
      select
      local.set 1
      global.get 1
      i32.eqz
      global.get 1
      i32.const 2
      i32.eq
      if (result i32) ;; label = @2
        global.get 2
        global.get 2
        i32.load
        i32.const 4
        i32.sub
        i32.store
        global.get 2
        i32.load
        i32.load
      else
        local.get 2
      end
      i32.eqz
      i32.or
      if ;; label = @2
        local.get 1
        call $next
        local.set 2
        i32.const 0
        global.get 1
        i32.const 1
        i32.eq
        br_if 1 (;@1;)
        drop
        local.get 2
        local.set 1
      end
      global.get 1
      i32.eqz
      if ;; label = @2
        local.get 0
        local.get 1
        i32.xor
        return
      end
      unreachable
    end
    local.set 2
    global.get 2
    i32.load
    local.get 2
    i32.store
    global.get 2
    global.get 2
    i32.load
    i32.const 4
    i32.add
    i32.store
    global.get 2
    i32.load
    local.tee 2
    local.get 0
    i32.store
    local.get 2
    local.get 1
    i32.store offset=4
    global.get 2
    global.get 2
    i32.load
    i32.const 8
    i32.add
    i32.store
    i32.const 0
  )
  (func $run (;7;) (type $step) (param i32) (result i32)
    (local i32 i32 i32 i32)
    global.get 1
    i32.const 2
    i32.eq
    if ;; label = @1
      global.get 2
      global.get 2
      i32.load
      i32.const 12
      i32.sub
      i32.store
      global.get 2
      i32.load
      local.tee 1
      i32.load
      local.set 0
      local.get 1
      i32.load offset=4
      local.set 3
      local.get 1
      i32.load offset=8
      local.set 2
    end
    block (result i32) ;; label = @1
      global.get 1
      i32.const 2
      i32.eq
      if ;; label = @2
        global.get 2
        global.get 2
        i32.load
        i32.const 4
        i32.sub
        i32.store
        global.get 2
        i32.load
        i32.load
        local.set 4
      end
      global.get 1
      i32.eqz
      local.get 4
      i32.eqz
      i32.or
      if ;; label = @2
        local.get 0
        call $direct
        local.set 1
        i32.const 0
        global.get 1
        i32.const 1
        i32.eq
        br_if 1 (;@1;)
        drop
        local.get 1
        local.set 3
      end
      global.get 1
      i32.eqz
      local.get 4
      i32.const 1
      i32.eq
      i32.or
      if ;; label = @2
        local.get 0
        call $indirect
        local.set 1
        i32.const 1
        global.get 1
        i32.const 1
        i32.eq
        br_if 1 (;@1;)
        drop
        local.get 1
        local.set 2
      end
      local.get 3
      local.get 2
      local.get 3
      i32.add
      global.get 1
      select
      local.set 3
      global.get 1
      i32.eqz
      local.get 4
      i32.const 2
      i32.eq
      i32.or
      if ;; label = @2
        local.get 0
        call $imported
        local.set 1
        i32.const 2
        global.get 1
        i32.const 1
        i32.eq
        br_if 1 (;@1;)
        drop
        local.get 1
        local.set 2
      end
      global.get 1
      i32.eqz
      if ;; label = @2
        local.get 0
        call $plain
        local.get 2
        local.get 3
        i32.add
        i32.add
        return
      end
      unreachable
    end
    local.set 1
    global.get 2
    i32.load
    local.get 1
    i32.store
    global.get 2
    global.get 2
    i32.load
    i32.const 4
    i32.add
    i32.store
    global.get 2
    i32.load
    local.tee 1
    local.get 0
    i32.store
    local.get 1
    local.get 3
    i32.store offset=4
    local.get 1
    local.get 2
    i32.store offset=8
    global.get 2
    global.get 2
    i32.load
    i32.const 12
    i32.add
    i32.store
    i32.const 0
  )
  (func $trap (;8;) (type $step) (param i32) (result i32)
    (local i32 i32)
    global.get 1
    i32.const 2
    i32.eq
    if ;; label = @1
      global.get 2
      global.get 2
      i32.load
      i32.const 8
      i32.sub
      i32.store
      global.get 2
      i32.load
      local.tee 1
      i32.load
      local.set 0
      local.get 1
      i32.load offset=4
      local.set 1
    end
    block (result i32) ;; label = @1
      global.get 1
      i32.eqz
      global.get 1
      i32.const 2
      i32.eq
      if (result i32) ;; label = @2
        global.get 2
        global.get 2
        i32.load
        i32.const 4
        i32.sub
        i32.store
        global.get 2
        i32.load
        i32.load
      else
        local.get 2
      end
      i32.eqz
      i32.or
      if ;; label = @2
        local.get 0
        call $pause
        local.set 2
        i32.const 0
        global.get 1
        i32.const 1
        i32.eq
        br_if 1 (;@1;)
        drop
        local.get 2
        local.set 1
      end
      global.get 1
      i32.eqz
      if ;; label = @2
        i32.const 7
        local.get 1
        local.get 0
        i32.sub
        i32.div_s
        return
      end
      unreachable
    end
    local.set 2
    global.get 2
    i32.load
    local.get 2
    i32.store
    global.get 2
    global.get 2
    i32.load
    i32.const 4
    i32.add
    i32.store
    global.get 2
    i32.load
    local.tee 2
    local.get 0
    i32.store
    local.get 2
    local.get 1
    i32.store offset=4
    global.get 2
    global.get 2
    i32.load
    i32.const 8
    i32.add
    i32.store
    i32.const 0
  )
  (func (;9;) (type 1) (param i32)
    i32.const 1
    global.set 1
    local.get 0
    global.set 2
    global.get 2
    i32.load
    global.get 2
    i32.load offset=4
    i32.gt_u
    if ;; label = @1
      unreachable
    end
  )
  (func (;10;) (type 2)
    i32.const 0
    global.set 1
    global.get 2
    i32.load
    global.get 2
    i32.load offset=4
    i32.gt_u
    if ;; label = @1
      unreachable
    end
  )
  (func (;11;) (type 1) (param i32)
    i32.const 2
    global.set 1
    local.get 0
    global.set 2
    global.get 2
    i32.load
    global.get 2
    i32.load offset=4
    i32.gt_u
    if ;; label = @1
      unreachable
    end
  )
  (func (;12;) (type 3) (result i32)
    global.get 1
  )
  (@custom "yurt.asyncify-recipes" (after code) "\04\e5\81\ed\f2G\e0\95\0e\03\a8IHi\0a\03,5\b7\f4p\15\a2\fa\d8],\92Hf\11\ca.n(\b5/\fd n\9d\02\00\f4\03\01\02\0c\09\0a\0b\0a\06\02\02\01\01\05A\00\7f\00~\04|\03?\02\1c\04\01\01\00\03?\01\0c\05\01\01\00\04\03\7f\02\10\06\7f\01\0c\07\04\03?\02\10\01\04A\01\7f\00\7f\02\04A\02\08\07\00M0\02$q\b1\08\90\d2\93\f4\cb\f1\c6\9aN")
)
