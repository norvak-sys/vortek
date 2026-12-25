"""Kleiner, deterministischer JSON-Schema-Subset-Validator (Draft 2020-12).

CA02: Unbekannte oder nicht unterstuetzte Schema-Konstrukte werden nicht mehr
still ignoriert. Vor der Validierung wird das Schema rekursiv gegen die
erlaubte Keyword-Menge geprueft; unbekannte sicherheitsrelevante Konstrukte
(z. B. oneOf/anyOf/not/patternProperties) ergeben einen Fehler (fail-closed).
"""

from __future__ import annotations

import json
import re
from typing import Any

_ISO_DT_RE = re.compile(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d{1,9})?(Z|[+-]\d{2}:\d{2})$")

# Bewusst kleine, explizit unterstuetzte Teilmenge. Annotationen ohne
# Validierungswirkung sind erlaubt; alles andere wird abgelehnt.
SUPPORTED_KEYWORDS = frozenset(
    {
        "$schema",
        "$id",
        "$ref",
        "$defs",
        "title",
        "description",
        "default",
        "examples",
        "type",
        "const",
        "enum",
        "required",
        "properties",
        "additionalProperties",
        "items",
        "minItems",
        "maxItems",
        "uniqueItems",
        "minProperties",
        "maxProperties",
        "minLength",
        "maxLength",
        "pattern",
        "format",
        "minimum",
        "maximum",
        "allOf",
        "if",
        "then",
        "else",
    }
)


def check_schema(schema: Any, path: str = "#") -> list[str]:
    """Prueft ein Schema auf unterstuetzte, wohlgeformte Konstrukte."""
    if not isinstance(schema, dict):
        return [f"{path}: schema_not_object"]
    errs: list[str] = []
    for key in schema:
        if key not in SUPPORTED_KEYWORDS:
            errs.append(f"{path}: unsupported_schema_keyword:{key}")
    if "format" in schema and schema["format"] != "date-time":
        errs.append(f"{path}: unsupported_schema_format:{schema['format']}")
    if "required" in schema:
        req = schema["required"]
        if not isinstance(req, list) or not all(isinstance(x, str) for x in req):
            errs.append(f"{path}: invalid_required")
    if "enum" in schema and not isinstance(schema["enum"], list):
        errs.append(f"{path}: invalid_enum")
    if "allOf" in schema:
        subs = schema["allOf"]
        if not isinstance(subs, list):
            errs.append(f"{path}: invalid_allOf")
        else:
            for idx, sub in enumerate(subs):
                errs.extend(check_schema(sub, f"{path}.allOf[{idx}]"))
    if "properties" in schema:
        props = schema["properties"]
        if not isinstance(props, dict):
            errs.append(f"{path}: invalid_properties")
        else:
            for name, sub in props.items():
                errs.extend(check_schema(sub, f"{path}.properties.{name}"))
    if "$defs" in schema:
        defs = schema["$defs"]
        if not isinstance(defs, dict):
            errs.append(f"{path}: invalid_defs")
        else:
            for name, sub in defs.items():
                errs.extend(check_schema(sub, f"{path}.$defs.{name}"))
    if "additionalProperties" in schema:
        addl = schema["additionalProperties"]
        if isinstance(addl, dict):
            errs.extend(check_schema(addl, f"{path}.additionalProperties"))
        elif not isinstance(addl, bool):
            errs.append(f"{path}: invalid_additionalProperties")
    if "items" in schema:
        items = schema["items"]
        if isinstance(items, dict):
            errs.extend(check_schema(items, f"{path}.items"))
        else:
            errs.append(f"{path}: unsupported_items_construct")
    for branch in ("if", "then", "else"):
        if branch in schema:
            errs.extend(check_schema(schema[branch], f"{path}.{branch}"))
    return errs


def _json_equal(a: Any, b: Any) -> bool:
    try:
        return json.dumps(a, sort_keys=True, separators=(",", ":"), ensure_ascii=False) == json.dumps(
            b, sort_keys=True, separators=(",", ":"), ensure_ascii=False
        )
    except (TypeError, ValueError):
        return False


def _type_ok(value: Any, expected: str) -> bool:
    if expected == "object":
        return isinstance(value, dict)
    if expected == "array":
        return isinstance(value, list)
    if expected == "string":
        return isinstance(value, str)
    if expected == "boolean":
        return isinstance(value, bool)
    if expected == "null":
        return value is None
    if expected == "integer":
        return isinstance(value, int) and not isinstance(value, bool)
    if expected == "number":
        return isinstance(value, (int, float)) and not isinstance(value, bool)
    return False


def _resolve_ref(ref: str, root: Any) -> Any:
    if not isinstance(ref, str) or not ref.startswith("#/"):
        return None
    target = root
    for part in ref[2:].split("/"):
        part = part.replace("~1", "/").replace("~0", "~")
        if not isinstance(target, dict) or part not in target:
            return None
        target = target[part]
    return target


def validate(instance: Any, schema: Any, root: Any = None, path: str = "$") -> list[str]:
    if root is None:
        schema_errs = check_schema(schema)
        if schema_errs:
            return schema_errs
        root = schema
    if not isinstance(schema, dict):
        return [f"{path}: schema_not_object"]
    if "$ref" in schema:
        target = _resolve_ref(schema["$ref"], root)
        if target is None:
            return [f"{path}: unresolved_ref:{schema['$ref']}"]
        return validate(instance, target, root, path)

    errs: list[str] = []

    if "allOf" in schema:
        for sub in schema["allOf"]:
            errs.extend(validate(instance, sub, root, path))
    if "if" in schema:
        cond_errs = validate(instance, schema["if"], root, path)
        if not cond_errs:
            if "then" in schema:
                errs.extend(validate(instance, schema["then"], root, path))
        elif "else" in schema:
            errs.extend(validate(instance, schema["else"], root, path))

    if "type" in schema:
        expected = schema["type"]
        types = expected if isinstance(expected, list) else [expected]
        if not any(_type_ok(instance, t) for t in types):
            errs.append(f"{path}: type_mismatch")
            return errs

    if "const" in schema and not _json_equal(instance, schema["const"]):
        errs.append(f"{path}: const_mismatch")
    if "enum" in schema and not any(_json_equal(instance, v) for v in schema["enum"]):
        errs.append(f"{path}: enum_mismatch")

    if isinstance(instance, str):
        if "minLength" in schema and len(instance) < schema["minLength"]:
            errs.append(f"{path}: too_short")
        if "maxLength" in schema and len(instance) > schema["maxLength"]:
            errs.append(f"{path}: too_long")
        if "pattern" in schema and not re.search(schema["pattern"], instance):
            errs.append(f"{path}: pattern_mismatch")
        if schema.get("format") == "date-time" and not _ISO_DT_RE.match(instance):
            errs.append(f"{path}: invalid_date_time")

    if isinstance(instance, (int, float)) and not isinstance(instance, bool):
        if "minimum" in schema and instance < schema["minimum"]:
            errs.append(f"{path}: below_minimum")
        if "maximum" in schema and instance > schema["maximum"]:
            errs.append(f"{path}: above_maximum")

    if isinstance(instance, list):
        if "minItems" in schema and len(instance) < schema["minItems"]:
            errs.append(f"{path}: too_few_items")
        if "maxItems" in schema and len(instance) > schema["maxItems"]:
            errs.append(f"{path}: too_many_items")
        if schema.get("uniqueItems"):
            seen: list[str] = []
            for item in instance:
                raw = json.dumps(item, sort_keys=True, separators=(",", ":"), ensure_ascii=False)
                if raw in seen:
                    errs.append(f"{path}: duplicate_items")
                    break
                seen.append(raw)
        if "items" in schema:
            for idx, item in enumerate(instance):
                errs.extend(validate(item, schema["items"], root, f"{path}[{idx}]"))

    if isinstance(instance, dict):
        if "minProperties" in schema and len(instance) < schema["minProperties"]:
            errs.append(f"{path}: too_few_properties")
        if "maxProperties" in schema and len(instance) > schema["maxProperties"]:
            errs.append(f"{path}: too_many_properties")
        for req in schema.get("required", []):
            if req not in instance:
                errs.append(f"{path}: missing_{req}")
        props = schema.get("properties", {})
        addl = schema.get("additionalProperties", True)
        for key, value in instance.items():
            if key in props:
                errs.extend(validate(value, props[key], root, f"{path}.{key}"))
            elif addl is False:
                errs.append(f"{path}: additional_property_{key}")
            elif isinstance(addl, dict):
                errs.extend(validate(value, addl, root, f"{path}.{key}"))
    return errs
