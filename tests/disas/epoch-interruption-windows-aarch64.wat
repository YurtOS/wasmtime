;;! target = "aarch64-pc-windows-msvc"
;;! test = "compile"
;;! flags = ["-Wepoch-interruption=y"]

(module (func (loop (br 0))))
;; wasm[0]::function[0]:
;;       stp     x29, x30, [sp, #-0x10]!
;;       mov     x29, sp
;;       ldur    x16, [x2, #8]
;;       ldur    x16, [x16, #0x10]
;;       add     x16, x16, #0x30
;;       cmp     sp, x16
;;       b.lo    #0x74
;;   1c: str     x21, [sp, #-0x10]!
;;       stp     x19, x20, [sp, #-0x10]!
;;       ldr     x19, [x2, #0x18]
;;       ldr     x12, [x19]
;;       ldr     x20, [x2, #8]
;;       mov     x21, x2
;;       ldr     x2, [x20, #8]
;;       cmp     x12, x2
;;       b.hs    #0x50
;;   40: ldr     x0, [x19]
;;       cmp     x0, x2
;;       b.hs    #0x5c
;;       b       #0x40
;;   50: mov     x2, x21
;;       bl      #0xe0
;;       b       #0x40
;;   5c: ldr     x2, [x20, #8]
;;       cmp     x0, x2
;;       b.lo    #0x40
;;   68: mov     x2, x21
;;       bl      #0xe0
;;       b       #0x40
;;   74: udf     #0xc11f
