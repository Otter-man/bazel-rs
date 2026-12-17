"""B101 (docs/RUNFILES_SHARED_TREE.md): programs that look beside a path
they resolved — `dirname BASH_SOURCE`, `dirname readlink -f $0`, a runfiles
MANIFEST lookup — find the other generated outputs there."""

def _docs(ctx):
    out = ctx.actions.declare_directory("docs-out")
    ctx.actions.run_shell(
        outputs = [out],
        command = "mkdir -p {d}/sub && echo docs-readme > {d}/README.md && echo nested > {d}/sub/n.txt".format(d = out.path),
    )
    return [DefaultInfo(files = depset([out]))]

docs = rule(implementation = _docs)

def _text(ctx):
    out = ctx.actions.declare_file(ctx.label.name + ".txt")
    ctx.actions.write(out, ctx.label.name + "-generated\n")
    return [DefaultInfo(files = depset([out]))]

text = rule(implementation = _text)

def _runfiles(ctx, executable):
    runfiles = ctx.runfiles(files = ctx.files.data + ctx.files.src + [executable])
    for dep in ctx.attr.data:
        runfiles = runfiles.merge(dep[DefaultInfo].default_runfiles)
    return runfiles

# sh_binary's shape: the executable is a symlink output to the source.
def _link_exe(ctx):
    exe = ctx.actions.declare_file(ctx.label.name)
    ctx.actions.symlink(output = exe, target_file = ctx.file.src, is_executable = True)
    return [DefaultInfo(executable = exe, runfiles = _runfiles(ctx, exe))]

# A generated executable: a regular file in bazel-out.
def _gen_exe(ctx):
    exe = ctx.actions.declare_file(ctx.label.name)
    ctx.actions.expand_template(template = ctx.file.src, output = exe, substitutions = {}, is_executable = True)
    return [DefaultInfo(executable = exe, runfiles = _runfiles(ctx, exe))]

_ATTRS = {
    "src": attr.label(allow_single_file = True),
    "data": attr.label_list(allow_files = True),
}

link_exe = rule(implementation = _link_exe, executable = True, attrs = _ATTRS)
gen_exe = rule(implementation = _gen_exe, executable = True, attrs = _ATTRS)

# Runfiles of other kinds: a root symlink and data built in the exec
# configuration.
def _extra_exe(ctx):
    exe = ctx.actions.declare_file(ctx.label.name)
    ctx.actions.expand_template(template = ctx.file.src, output = exe, substitutions = {}, is_executable = True)
    runfiles = ctx.runfiles(
        files = ctx.files.data + ctx.files.exec_data + ctx.files.src + [exe],
        root_symlinks = {"rootlink.txt": ctx.file.root_link},
    )
    for dep in ctx.attr.data:
        runfiles = runfiles.merge(dep[DefaultInfo].default_runfiles)
    return [DefaultInfo(executable = exe, runfiles = runfiles)]

extra_exe = rule(implementation = _extra_exe, executable = True, attrs = {
    "src": attr.label(allow_single_file = True),
    "data": attr.label_list(allow_files = True),
    "exec_data": attr.label_list(allow_files = True, cfg = "exec"),
    "root_link": attr.label(allow_single_file = True),
})
