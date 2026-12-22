# Trusted, metadata-only parser. This process never executes submitted source.
import ast
import builtins
import codecs
import copy
import io
import json
import symtable
import sys
import tokenize

DENIED = {
    'monitoring',
    '__del__', '__builtins__', '__import__', 'eval', 'exec', 'compile',
    'globals', 'locals', 'vars', 'getattr', 'setattr', 'delattr', 'dir',
    'type', 'object', 'super', 'id', 'breakpoint', 'input', 'open', 'print',
    'settrace', 'setprofile', 'addaudithook', 'finalize', 'attrgetter', 'methodcaller',
}
MODULE_DENIED = {
    'gc', 'weakref', '_weakref', 'atexit', 'signal', '_signal', 'os', 'posix',
    '_thread', 'threading', 'multiprocessing', 'subprocess', 'ctypes', '_ctypes',
    'mmap', 'fcntl', 'resource', 'socket', '_socket', '_posixsubprocess',
    '_multiprocessing', 'importlib', '_imp', 'marshal', 'pickle',
}
PURE_BUILTINS = set('abs all any ascii bin bool chr dict divmod enumerate filter float format frozenset hash hex int isinstance issubclass iter len list map max min next oct ord pow range repr reversed round set slice sorted str sum tuple zip'.split())
PURE_BUILTINS.update(name for name, value in vars(builtins).items()
                     if isinstance(value, type) and issubclass(value, BaseException))
SAFE_MODULES = set('math bisect heapq struct json unicodedata itertools functools collections re statistics operator sys'.split())
DATA_ATTRIBUTES = set('append extend insert remove pop clear index count sort reverse copy get keys values items update setdefault popitem union intersection difference symmetric_difference issubset issuperset isdisjoint add discard intersection_update difference_update symmetric_difference_update lower upper casefold capitalize title swapcase strip lstrip rstrip split rsplit splitlines partition rpartition join replace find rfind rindex startswith endswith encode isalnum isalpha isascii isdecimal isdigit isidentifier islower isnumeric isprintable isspace istitle isupper center ljust rjust zfill format format_map removeprefix removesuffix maketrans translate bit_count bit_length to_bytes from_bytes as_integer_ratio is_integer conjugate real imag numerator denominator'.split())
SYS_ATTRIBUTES = set('getrecursionlimit setrecursionlimit getswitchinterval setswitchinterval gettrace getprofile version_info maxsize float_info int_info'.split())


class Refusal(Exception):
    pass


def refuse(message):
    raise Refusal('Python not supported: ' + message)


def literal(node):
    if node is None:
        return True
    if isinstance(node, ast.Constant):
        return node.value is None or type(node.value) in (bool, int, float, str)
    if isinstance(node, ast.Tuple):
        return all(literal(value) for value in node.elts)
    return (isinstance(node, ast.UnaryOp) and isinstance(node.op, (ast.UAdd, ast.USub))
            and isinstance(node.operand, ast.Constant)
            and type(node.operand.value) in (int, float))


def annotation(node):
    return node is None or (isinstance(node, ast.Constant)
                            and (node.value is None or type(node.value) is str))


def reject_monitoring_import(item):
    names = [alias.name for alias in item.names] if isinstance(item, ast.Import) else [item.module or '']
    if any(name == 'sys.monitoring' or name.startswith('sys.monitoring.') for name in names):
        refuse('sys.monitoring instrumentation')
    if isinstance(item, ast.ImportFrom) and item.module == 'sys' and any(alias.name == 'monitoring' for alias in item.names):
        refuse('sys.monitoring instrumentation')


def inspect_function(node, source, packages, entry):
    imported = {}
    for item in ast.walk(node):
        if isinstance(item, (ast.FunctionDef, ast.AsyncFunctionDef)) and item.name == '__del__':
            refuse('__del__ deferred finalization')
        if isinstance(item, ast.Name) and item.id in DENIED:
            refuse(item.id)
        if isinstance(item, ast.Attribute) and (item.attr in DENIED or item.attr.startswith('__')):
            refuse(item.attr)
        if isinstance(item, ast.Constant) and item.value == '__del__':
            refuse('__del__ dynamic finalization')
        if isinstance(item, (ast.Import, ast.ImportFrom)):
            reject_monitoring_import(item)
            if isinstance(item, ast.ImportFrom) and item.level:
                refuse('relative imports are not enabled')
            names = [alias.name for alias in item.names] if isinstance(item, ast.Import) else [item.module or '']
            for name in names:
                root = name.split('.')[0]
                if any(part.startswith('_') for part in name.split('.')[1:]):
                    refuse('private dependency implementation ' + name)
                if root in MODULE_DENIED:
                    refuse('dependency ' + root)
                if root not in SAFE_MODULES and root not in packages:
                    refuse('dependency not allowlisted: ' + root)
            if isinstance(item, ast.Import):
                for alias in item.names:
                    imported[alias.asname or alias.name.split('.')[0]] = alias.name
            else:
                for alias in item.names:
                    if alias.name == '*' or alias.name in DENIED or alias.name.startswith('_'):
                        refuse('import ' + alias.name)
                    if item.module == 'sys' and alias.name not in SYS_ATTRIBUTES:
                        refuse('module attribute ' + alias.name)
                    imported[alias.asname or alias.name] = item.module + '.' + alias.name
    for item in ast.walk(node):
        if isinstance(item, (ast.AsyncFunctionDef, ast.Await, ast.Yield, ast.YieldFrom)):
            refuse('async/generator functions')
        if isinstance(item, ast.ClassDef):
            refuse('local classes')
        if isinstance(item, (ast.Global, ast.Nonlocal)):
            refuse('global/nonlocal state')
        if isinstance(item, ast.NamedExpr):
            refuse('assignment expressions')
        if isinstance(item, (ast.FunctionDef, ast.Lambda)):
            if getattr(item, 'type_params', []):
                refuse('type parameters')
            if any(not literal(value) for value in item.args.defaults + item.args.kw_defaults):
                refuse('mutable or executable defaults')
            args = item.args.posonlyargs + item.args.args + item.args.kwonlyargs
            args += [value for value in (item.args.vararg, item.args.kwarg) if value]
            if any(not annotation(value.annotation) for value in args) or not annotation(getattr(item, 'returns', None)):
                refuse('annotation evaluation')
            if item is not node and getattr(item, 'decorator_list', []):
                refuse('nested decorators')
        if isinstance(item, ast.Attribute):
            if not isinstance(item.ctx, ast.Load):
                refuse('attribute mutation')
            if isinstance(item.value, ast.Name) and item.value.id == entry:
                refuse('function attribute state')
            root = item.value
            while isinstance(root, ast.Attribute):
                root = root.value
            module = imported.get(root.id) if isinstance(root, ast.Name) else None
            if module:
                if item.attr.startswith('_') or (module == 'sys' and item.attr not in SYS_ATTRIBUTES):
                    refuse('module attribute ' + item.attr)
            elif item.attr not in DATA_ATTRIBUTES:
                refuse('unmodeled attribute ' + item.attr)
    table = symtable.symtable(source, '<source>', 'exec')
    globals_used = set()
    def check(table):
        for symbol in table.get_symbols():
            if symbol.is_referenced() and symbol.is_global():
                globals_used.add(symbol.get_name())
                if symbol.get_name() not in PURE_BUILTINS | {entry}:
                    refuse('unresolved global ' + symbol.get_name())
        for child in table.get_children():
            check(child)
    # The module binds the entry; only function scopes participate.
    for child in table.get_children():
        check(child)
    return globals_used


def import_requests(node):
    requests = []
    for value in ast.walk(node):
        if isinstance(value, ast.Import):
            requests.extend({'module': alias.name, 'names': [], 'level': 0}
                            for alias in value.names)
        elif isinstance(value, ast.ImportFrom):
            requests.append({'module': value.module or '',
                             'names': [alias.name for alias in value.names],
                             'level': value.level})
        if len(requests) > 4096:
            refuse('import graph exceeds 4096 modules')
    return requests


def dedent_tokens(source, indent):
    if not indent:
        return source
    protected, fstrings = set(), []
    for token in tokenize.generate_tokens(io.StringIO(source).readline):
        if token.type == tokenize.STRING:
            protected.update(range(token.start[0] + 1, token.end[0] + 1))
        elif token.type == tokenize.FSTRING_START:
            fstrings.append(token.start[0])
        elif token.type == tokenize.FSTRING_END:
            protected.update(range(fstrings.pop() + 1, token.end[0] + 1))
    return ''.join(line[len(indent):] if index not in protected and line.startswith(indent) else line
                   for index, line in enumerate(physical_lines(source), 1))


def physical_lines(text):
    # Source positions count physical LF/CRLF lines, not Unicode string separators.
    return list(io.StringIO(text))


def utf8_source(text):
    encoding, _ = tokenize.detect_encoding(io.BytesIO(text.encode('utf-8')).readline)
    if codecs.lookup(encoding).name not in {'utf-8', 'utf-8-sig'}:
        refuse('source encoding must be UTF-8')
    return text[1:] if text.startswith('\ufeff') else text


def analyze(request):
    source = request['source']
    if len(source.encode()) > 256 * 1024:
        refuse('declaration exceeds 256 KiB')
    # File selection is parsed in its original context, never by dedenting a
    # string literal or by executing the surrounding module/class body.
    full = utf8_source(request.get('file', source))
    tree = ast.parse(full, filename='<source>')
    start, end = request.get('start', 1), request.get('end', len(physical_lines(full)))
    matches = []
    def visit(body, parent=None):
        for node in body:
            if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)):
                first = min([node.lineno] + [d.lineno for d in node.decorator_list])
                if first == start and node.end_lineno == end:
                    matches.append((node, parent))
            elif isinstance(node, ast.ClassDef) and parent is None:
                visit(node.body, node)
    visit(tree.body)
    if len(matches) != 1:
        refuse('range must contain exactly one complete function or method; imports/helpers must be inside the function')
    node, parent = matches[0]
    if not request.get('file') and (len(tree.body) != 1 or tree.body[0] is not node):
        refuse('one declaration, without surrounding module state, is required; imports/helpers must be inside the function')
    entry = request.get('entry') or node.name
    if node.name != entry:
        refuse('entry does not match declaration')
    signature_args = node.args.posonlyargs + node.args.args + node.args.kwonlyargs
    signature_args += [value for value in (node.args.vararg, node.args.kwarg) if value]
    if any(not annotation(value.annotation) for value in signature_args) or not annotation(node.returns):
        refuse('annotation evaluation')
    if any(not literal(value) for value in node.args.defaults + node.args.kw_defaults):
        refuse('mutable or executable defaults')
    decorators = []
    for decorator in node.decorator_list:
        if not isinstance(decorator, ast.Name) or decorator.id not in ('staticmethod', 'classmethod'):
            refuse('stateful or executable decorator')
        decorators.append(decorator.id)
    if len(decorators) > 1 or (decorators and parent is None):
        refuse('decorator context')
    lines = physical_lines(full)
    selected = ''.join(lines[node.lineno - 1:node.end_lineno])
    indent = lines[node.lineno - 1][:node.col_offset]
    measured = dedent_tokens(selected, indent)
    receiver, receiver_prefix, receiver_comma = None, None, False
    if parent is not None and decorators != ['staticmethod']:
        args = node.args.posonlyargs + node.args.args
        if not args:
            refuse('method needs an unused receiver')
        receiver = args[0].arg
        if any(isinstance(value, ast.Name) and value.id == receiver for statement in node.body for value in ast.walk(statement)):
            refuse('method receiver or class state is used')
        # Token positions, rather than character searches, retain comments and
        # nested/string syntax in the remaining signature exactly.
        tokens = list(tokenize.generate_tokens(io.StringIO(measured).readline))
        left = next(i for i, token in enumerate(tokens) if token.string == '(')
        right, depth = left + 1, 0
        while True:
            value = tokens[right].string
            if depth == 0 and value in (',', ')', '/'):
                break
            if value in ('(', '[', '{'):
                depth += 1
            elif value in (')', ']', '}'):
                depth -= 1
            right += 1
        stop = tokens[right].end if tokens[right].string == ',' else tokens[right].start
        following = right + 1
        while tokens[following].type in (tokenize.NL, tokenize.COMMENT):
            following += 1
        if node.args.posonlyargs and len(node.args.posonlyargs) == 1:
            if tokens[following].string == '/':
                following += 1
                stop = tokens[following].end if tokens[following].string == ',' else tokens[following].start
            elif tokens[right].string == '/':
                stop = tokens[right].end
        def offset(position):
            rows = physical_lines(measured)
            return sum(map(len, rows[:position[0] - 1])) + position[1]
        receiver_prefix = measured[offset(tokens[left].end):offset(stop)]
        receiver_comma = any(token.string == ',' and token.end == stop for token in tokens)
        measured = measured[:offset(tokens[left].end)] + measured[offset(stop):]
    normalized = ast.parse(measured)
    expected = copy.deepcopy(node)
    expected.decorator_list = []
    if receiver is not None:
        count = len(expected.args.posonlyargs) + len(expected.args.args)
        if len(expected.args.defaults) == count:
            expected.args.defaults = expected.args.defaults[1:]
        if expected.args.posonlyargs:
            expected.args.posonlyargs = expected.args.posonlyargs[1:]
        else:
            expected.args.args = expected.args.args[1:]
    expected = ast.Module(body=[expected], type_ignores=[])
    if ast.dump(expected, include_attributes=False) != ast.dump(normalized, include_attributes=False):
        refuse('source adapter changed executable nodes or string constants')
    declaration = normalized.body[0]
    packages = set(request.get('packages', []))
    if request.get('range_only', False):
        # Range proof is structural, not dependency admission. Execution still
        # independently resolves every requested module against its allowlist.
        packages.update(value['module'].split('.')[0] for value in import_requests(declaration) if value['module'])
    globals_used = inspect_function(declaration, measured, packages, entry)
    if parent is not None:
        if parent.bases or parent.keywords or parent.decorator_list:
            refuse('inherited, metaclass or decorated class context')
        if entry in globals_used:
            refuse('method uses an implicit module global')
    if request.get('file'):
        bindings = symtable.symtable(full, '<source>', 'exec')
        entry_bindings = []
        class ModuleBindings(ast.NodeVisitor):
            def visit_FunctionDef(self, value):
                if value.name == entry:
                    entry_bindings.append(value)
            visit_AsyncFunctionDef = visit_FunctionDef
            visit_ClassDef = visit_FunctionDef
            def visit_Lambda(self, value):
                pass
            def visit_Name(self, value):
                if value.id == entry and isinstance(value.ctx, (ast.Store, ast.Del)):
                    entry_bindings.append(value)
            def visit_Import(self, value):
                if any((alias.asname or alias.name.split('.')[0]) == entry for alias in value.names):
                    entry_bindings.append(value)
            def visit_ImportFrom(self, value):
                if any((alias.asname or alias.name) == entry for alias in value.names):
                    entry_bindings.append(value)
            def visit_ExceptHandler(self, value):
                if value.name == entry:
                    entry_bindings.append(value)
                self.generic_visit(value)
            def visit_MatchAs(self, value):
                if value.name == entry:
                    entry_bindings.append(value)
                self.generic_visit(value)
            visit_MatchStar = visit_MatchAs
            def visit_MatchMapping(self, value):
                if value.rest == entry:
                    entry_bindings.append(value)
                self.generic_visit(value)
        ModuleBindings().visit(tree)
        if any(value.get_name() == '__builtins__' and (value.is_assigned() or value.is_imported()) for value in bindings.get_symbols()):
            refuse('rebound builtins context')
        if parent is None and entry in globals_used and entry_bindings != [node]:
            refuse('rebound entry is an implicit module global')
        for symbol in bindings.get_symbols():
            name = symbol.get_name()
            if name in globals_used | set(decorators) and (symbol.is_assigned() or symbol.is_imported()):
                if not (parent is None and name == entry):
                    refuse('shadowed builtin or implicit module global ' + name)
        if parent is not None:
            context = next(child for child in bindings.get_children() if child.get_name() == parent.name and child.get_lineno() == parent.lineno)
            for symbol in context.get_symbols():
                if symbol.get_name() in decorators and (symbol.is_assigned() or symbol.is_imported()):
                    refuse('shadowed builtin decorator ' + symbol.get_name())
        if any(isinstance(value, ast.ImportFrom) and any(alias.name == '*' for alias in value.names) for value in tree.body):
            refuse('unknown wildcard module context')
    answer = {'code': measured, 'entry': entry,
            'ast': ast.dump(normalized, include_attributes=False),
            'indent': indent, 'receiver': receiver, 'decorators': decorators,
            'receiver_prefix': receiver_prefix, 'receiver_comma': receiver_comma,
            'imports': import_requests(declaration)}
    if request.get('scaffold', False):
        answer['input_types'] = scaffold_types(declaration)
    return answer


def scaffold_types(node):
    def hint(value):
        scalar = {'int': {'type': 'number', 'domain': 'integer'},
                  'float': {'type': 'number'}, 'bool': {'type': 'boolean'}, 'str': {'type': 'string'}}
        if isinstance(value, ast.Name):
            return scalar.get(value.id)
        if isinstance(value, ast.Subscript) and isinstance(value.value, ast.Name) and value.value.id == 'list':
            inner = hint(value.slice)
            return {'type': 'array', 'items': inner} if inner else None
    if node.args.vararg or node.args.kwarg or node.args.kwonlyargs:
        return None
    values = []
    for arg in node.args.posonlyargs + node.args.args:
        if not isinstance(arg.annotation, ast.Constant) or type(arg.annotation.value) is not str:
            return None
        try:
            value = hint(ast.parse(arg.annotation.value, mode='eval').body)
        except (SyntaxError, ValueError, RecursionError):
            return None
        if value is None:
            return None
        values.append(value)
    return values


def restore(request):
    original = request['restore']
    candidate = analyze({'source': request['source'], 'entry': original['entry'], 'range_only': True})
    emitted = candidate['code']
    if original['receiver'] is not None:
        tokens = list(tokenize.generate_tokens(io.StringIO(emitted).readline))
        left = next(token for token in tokens if token.string == '(')
        rows = physical_lines(emitted)
        offset = sum(map(len, rows[:left.end[0] - 1])) + left.end[1]
        emitted = emitted[:offset] + original['receiver_prefix'] + emitted[offset:]
    indent = original['indent']
    protected, fstrings = set(), []
    for token in tokenize.generate_tokens(io.StringIO(emitted).readline):
        if token.type == tokenize.STRING:
            protected.update(range(token.start[0] + 1, token.end[0] + 1))
        elif token.type == tokenize.FSTRING_START:
            fstrings.append(token.start[0])
        elif token.type == tokenize.FSTRING_END:
            protected.update(range(fstrings.pop() + 1, token.end[0] + 1))
    emitted = ''.join(line if index in protected else indent + line
                      for index, line in enumerate(physical_lines(emitted), 1))
    emitted = ''.join(indent + '@' + name + '\n' for name in original['decorators']) + emitted
    context = 'class SourceContext:\n' + emitted if indent else emitted
    proven = analyze({'source': emitted, 'file': context, 'start': 2 if indent else 1,
                      'end': len(physical_lines(context)), 'entry': original['entry'], 'range_only': True})
    if proven['ast'] != candidate['ast']:
        refuse('source adapter changed executable nodes or string constants')
    return {'source': emitted}


def dependency(request):
    source = utf8_source(request['module_source'])
    if len(source.encode('utf-8')) > 8 * 1024 * 1024:
        refuse('dependency source exceeds 8 MiB')
    tree = ast.parse(source, type_comments=True)
    if not request.get('trusted_stdlib', False):
        package_denied = DENIED | {'__build_class__', 'ABCMeta', 'EnumMeta', 'EnumType', 'Enum', 'IntEnum', 'StrEnum', 'Flag', 'IntFlag', 'ReprEnum', 'RegexFlag', 'modules', 'meta_path', 'path_hooks', 'path_importer_cache', 'stdin', 'stdout', 'stderr'}
        for item in ast.walk(tree):
            if isinstance(item, ast.Name) and isinstance(item.ctx, (ast.Store, ast.Del)) and item.id in {'__name__', '__package__', '__spec__', '__loader__', '__file__', '__builtins__', '__module__', '__qualname__'}:
                refuse('dependency interpreter context mutation')
            if isinstance(item, (ast.FunctionDef, ast.AsyncFunctionDef)) and item.name == '__del__':
                refuse('__del__ deferred finalization')
            if isinstance(item, ast.Name) and item.id in package_denied - {'open', 'print'}:
                refuse('dependency capability ' + item.id)
            if isinstance(item, ast.Attribute) and (item.attr in package_denied or item.attr.startswith('_')):
                refuse('dependency capability ' + item.attr)
            if isinstance(item, ast.Constant) and item.value == '__del__':
                refuse('__del__ dynamic finalization')
            if isinstance(item, (ast.Import, ast.ImportFrom)):
                reject_monitoring_import(item)
                names = [alias.name for alias in item.names] if isinstance(item, ast.Import) else [item.module or '']
                if any(name.split('.')[0] in MODULE_DENIED | {'builtins'} for name in names):
                    refuse('prohibited package dependency')
                if isinstance(item, ast.ImportFrom) and any(alias.name in package_denied for alias in item.names):
                    refuse('prohibited package import binding')
    if request.get('trusted_stdlib', False):
        # Only initialization executes here. Lazy imports must already be in the
        # sealed graph; an unprepared lazy dependency remains unsupported.
        class InitializationImports(ast.NodeTransformer):
            def visit_FunctionDef(self, node):
                return None
            visit_AsyncFunctionDef = visit_FunctionDef
            def visit_If(self, node):
                if isinstance(node.test, ast.Compare) and isinstance(node.test.left, ast.Name) and node.test.left.id == '__name__':
                    return None
                return self.generic_visit(node)
        tree = InitializationImports().visit(tree)
    requests = import_requests(tree)
    if len(requests) > 4096:
        refuse('dependency import count exceeds its bound')
    return {'imports': requests}


try:
    request = json.load(sys.stdin)
    answer = {'ok': True, **(restore(request) if 'restore' in request else dependency(request) if 'module_source' in request else analyze(request))}
except (Refusal, SyntaxError, ValueError, TypeError, KeyError, StopIteration, tokenize.TokenError, RecursionError) as error:
    answer = {'ok': False, 'error': str(error)[:240], 'invalid': isinstance(error, (SyntaxError, tokenize.TokenError)) or 'range must contain exactly one' in str(error)}
sys.stdout.write(json.dumps(answer, ensure_ascii=True, allow_nan=False) + '\n')
