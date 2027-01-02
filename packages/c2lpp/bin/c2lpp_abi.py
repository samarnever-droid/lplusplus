"""Small native ABI adapters for values the L++ C ABI cannot express.

Only arithmetic and the actual external call cross this boundary. Loads,
stores, control flow and argument evaluation stay in the translated unit.
"""
import re


_TYPES = {"ptr": "void *", "i1": "_Bool", "i8": "unsigned char",
          "i16": "unsigned short", "i32": "unsigned", "i64": "unsigned long",
          "float": "float", "double": "double"}
_PARAMS = {**_TYPES, "x86_fp80": "long double", "fp128": "__float128"}


def _bits(value, kind):
    if kind == "float":
        value = f"(double){value}"
    if kind in ("double", "float"):
        return f"((union {{ double f; long i; }}){{.f={value}}}).i"
    return f"(long){value}"


def _pair_bridge(name, result, params, adapter):
    fields = [_TYPES[t] for t in result]
    native = ", ".join(_PARAMS[t] for t in params) or "void"
    formals, values, actuals = [], [], []
    for i, t in enumerate(params):
        if t in ("x86_fp80", "fp128"):
            formals.extend([f"long a{i}", f"long h{i}"])
            values.extend([f"a{i}", f"h{i}"])
            actuals.append(f"((union {{ long w[2]; {_PARAMS[t]} f; }}){{.w={{a{i},h{i}}}}}).f")
        else:
            formals.append(f"{'double' if t in ('double', 'float') else 'long'} a{i}")
            values.append(f"a{i}")
            actuals.append(f"({_TYPES[t]})a{i}")
    args = ", ".join(formals) or "void"
    forwarded = ", ".join(values)
    call = ", ".join(actuals)
    return f"""
extern long c2lpp_pair_{name}({args}) __attribute__((weak));
typedef struct {{ {fields[0]} lo; {fields[1]} hi; }} {adapter}_pair;
extern {adapter}_pair {adapter}_target({native}) __asm__("{name}");
long {adapter}({args}) {{
    if (c2lpp_pair_{name}) return c2lpp_pair_{name}({forwarded});
    {adapter}_pair r = {adapter}_target({call});
    _ret1_set({_bits("r.hi", result[1])});
    return {_bits("r.lo", result[0])};
}}
"""


def _wide_constant(match):
    # LLVM prints fp128 with the low 64 bits first.
    bits = match[1]
    if bits.startswith("L"):
        return str(int(bits[17:] + bits[1:17], 16))
    return str(int(bits[1:], 16))


def _wide_bridge(adapter, ty, op):
    operator = {"fadd": "+", "fsub": "-", "fmul": "*", "fdiv": "/",
                "ogt": ">", "olt": "<", "oge": ">=", "ole": "<=",
                "oeq": "==", "une": "!="}[op]
    native = "long double" if ty == "x86_fp80" else "__float128"
    expr = f"a.f {operator} b.f"
    body = f"return {expr};"
    if op.startswith("f"):
        body = f"bits r = {{0}}; r.f = {expr}; _ret1_set(r.hi); return r.lo;"
    return f"""
long {adapter}(long al, long ah, long bl, long bh) {{
    typedef union {{ struct {{ long lo, hi; }}; {native} f; }} bits;
    bits a = {{.lo=al,.hi=ah}}, b = {{.lo=bl,.hi=bh}};
    {body}
}}
"""


def adapt_ir(source, uid):
    adapters = {}
    declarations = []
    # Preserve the pair result in the translated ABI. Do not change calls
    # to defined functions, which already publish the second field.
    pairs = {}
    for decl in re.finditer(r"^declare [^{\n]*\{ (\w+), (\w+) \} @([\w]+)\((.*)\)(?: [^()]*)?$", source, re.M):
        lo, hi, name, args = decl.groups()
        params = [arg.split()[0] for arg in args.split(",") if arg.strip()]
        if lo in _TYPES and hi in _TYPES and all(t in _PARAMS for t in params):
            adapter = f"c2abi_{uid}_{name}"
            pairs[name] = adapter
            adapters[adapter] = _pair_bridge(name, (lo, hi), params, adapter)
    if pairs:
        source = re.sub(r"@(\w+)(?=\()", lambda m: "@" + pairs.get(m[1], m[1]), source)
    if "@llvm.readcyclecounter(" in source:
        counter = f"c2abi_{uid}_cycles"
        source = source.replace("@llvm.readcyclecounter(", f"@{counter}(")
        adapters[counter] = f"long {counter}(void) {{ return __builtin_readcyclecounter(); }}\n"
    if "x86_fp80" in source or "fp128" in source:
        if "@llvm.frexp.f80.i32(" in source:
            frexp = f"c2abi_{uid}_frexp80"
            source = source.replace("@llvm.frexp.f80.i32(", f"@{frexp}(")
            adapters[frexp] = f"""
extern void _ret2_set(long);
long {frexp}(long lo, long hi) {{
    union {{ long w[2]; long double f; }} x = {{.w={{lo,hi}}}}, r = {{0}};
    int exp = 0;
    r.f = __builtin_frexpl(x.f, &exp);
    _ret1_set(r.w[1]);
    _ret2_set(exp);
    return r.w[0];
}}
"""
        def lower(line):
            if not re.search(r"\b(x86_fp80|fp128)\b", line) or line.startswith((";", "!", "source_filename")) or 'c"' in line:
                return line
            line = re.sub(r"0x(K[\dA-Fa-f]{20}|L[\dA-Fa-f]{32})", _wide_constant, line)
            # Clang requires a constant classification mask.
            classify = re.search(r"@llvm.is.fpclass.f80\(x86_fp80 ([^,]+), i32 (\d+)\)", line)
            if classify:
                value, mask = classify.groups()
                adapter = f"c2abi_{uid}_class80_{mask}"
                if adapter not in adapters:
                    adapters[adapter] = f"""
long {adapter}(long lo, long hi) {{
    union {{ long w[2]; long double f; }} x = {{.w={{lo,hi}}}};
    return __builtin_isfpclass(x.f, {mask});
}}
"""
                    declarations.append(f"declare i1 @{adapter}(i128)")
                return line.replace(classify[0], f"@{adapter}(i128 {value})")
            operation = re.match(r"(\s*%[^ ]+ = )(?:fcmp )?(\w+) (x86_fp80|fp128) ([^,]+), ([^, ]+)", line)
            if operation and operation[2] in ("fadd", "fsub", "fmul", "fdiv", "ogt", "olt", "oge", "ole", "oeq", "une"):
                prefix, op, ty, a, b = operation.groups()
                adapter = f"c2abi_{uid}_{ty}_{op}"
                result = "i128" if op.startswith("f") else "i1"
                if adapter not in adapters:
                    adapters[adapter] = _wide_bridge(adapter, ty, op)
                    declarations.append(f"declare {result} @{adapter}(i128, i128)")
                return f"{prefix}call {result} @{adapter}(i128 {a}, i128 {b})"
            return re.sub(r"\b(x86_fp80|fp128)\b", "i128", line)
        source = "\n".join(lower(line) for line in source.splitlines()) + "\n"
        source += "\n".join(declarations) + "\n"
    bridge = ""
    if adapters:
        bridge = "extern void _ret1_set(long);\n" + "".join(adapters.values())
    return source, bridge
