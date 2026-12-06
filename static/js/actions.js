// Declarative page behaviours, driven by data attributes.
//
// The Content-Security-Policy has no 'unsafe-inline' for scripts, so an
// inline handler attribute (onclick=, onsubmit=, onchange=) never runs,
// and htmx's hx-on:* needs 'unsafe-eval' and never runs either. Templates
// declare the behaviour with a data attribute instead and this file, loaded
// with the page's nonce, carries it out through listeners delegated from
// the document — so markup swapped in later by htmx is covered too.
//
//   data-confirm="Question?"          on a <form> or its submit button:
//                                     ask before submitting.
//   data-action="print"               window.print()
//   data-action="reload"              reload the page
//   data-action="clear"               empty the element named by data-target
//   data-action="refresh"             fire "refresh" on the element named by
//                                     data-target
//   data-load-action="reload"         on markup htmx swaps in: carry out the
//                                     named action (any of the above) once
//                                     data-delay milliseconds have passed
//   data-sync-value="#other"          on change, copy this value into #other;
//                                     data-sync-default fills in for blank
//   data-checked-into="field"         on change, write "true"/"false" into
//                                     the form's field of that name, and the
//                                     data-on / data-off text into the
//                                     [data-checked-label] beside it
//   data-refresh="#list"              after this element's htmx request,
//                                     fire "refresh" on #list
//   data-clear-on-success             empty this container once an htmx
//                                     request made from inside it succeeds
//
// Attribute values are only ever used as text or as a selector written in
// a template; nothing here evaluates them or inserts them as HTML.
//
// A fragment never carries a <script> of its own. Left to itself htmx
// re-creates every script element in the markup it swaps in, and
// 'strict-dynamic' trusts whatever a nonced script creates — so such a
// script would run with any nonce or none, and so would one injected into
// a fragment, which is what the policy is there to stop. htmx is therefore
// told to leave script tags in swapped markup alone, and a fragment that
// needs behaviour declares it with data-load-action.
(function () {
    'use strict';

    if (window.htmx) { window.htmx.config.allowScriptTags = false; }

    function target(element, attribute) {
        var selector = element.getAttribute(attribute);
        return selector ? document.querySelector(selector) : null;
    }

    // Capture phase, so a declined confirm stops the event before htmx or
    // any other submit listener on the form can act on it.
    document.addEventListener('submit', function (event) {
        var submitter = event.submitter;
        var message = (submitter && submitter.getAttribute('data-confirm'))
            || event.target.getAttribute('data-confirm');
        if (message && !window.confirm(message)) {
            event.preventDefault();
            event.stopPropagation();
        }
    }, true);

    var actions = {
        print: function () { window.print(); },
        reload: function () { window.location.reload(); },
        clear: function (element) {
            var box = target(element, 'data-target');
            if (box) { box.replaceChildren(); }
        },
        refresh: function (element) {
            var list = target(element, 'data-target');
            if (list && window.htmx) { window.htmx.trigger(list, 'refresh'); }
        },
    };

    document.addEventListener('click', function (event) {
        var element = event.target.closest('[data-action]');
        if (!element) { return; }
        var action = actions[element.getAttribute('data-action')];
        if (action) { action(element); }
    });

    document.addEventListener('change', function (event) {
        var element = event.target;

        var mirror = target(element, 'data-sync-value');
        if (mirror) {
            mirror.value = element.value || element.getAttribute('data-sync-default') || '';
        }

        var fieldName = element.getAttribute('data-checked-into');
        if (fieldName && element.form) {
            var field = element.form.elements.namedItem(fieldName);
            if (field) { field.value = element.checked ? 'true' : 'false'; }
            var label = element.parentElement.querySelector('[data-checked-label]');
            if (label) {
                label.textContent = label.getAttribute(element.checked ? 'data-on' : 'data-off');
            }
        }
    });

    // htmx fires htmx:load on each element it swaps in, and once on the
    // body when the page itself has loaded; only swapped markup counts.
    document.addEventListener('htmx:load', function (event) {
        var added = event.detail && event.detail.elt;
        if (!added || !added.querySelectorAll || added === document.body) { return; }

        var marked = Array.prototype.slice.call(added.querySelectorAll('[data-load-action]'));
        if (added.hasAttribute('data-load-action')) { marked.push(added); }
        marked.forEach(function (element) {
            var action = actions[element.getAttribute('data-load-action')];
            if (!action) { return; }
            var delay = parseInt(element.getAttribute('data-delay'), 10) || 0;
            window.setTimeout(function () { action(element); }, delay);
        });
    });

    document.addEventListener('htmx:afterRequest', function (event) {
        var source = event.detail && event.detail.elt;
        if (!source || !source.closest) { return; }

        var list = target(source, 'data-refresh');
        if (list && window.htmx) { window.htmx.trigger(list, 'refresh'); }

        var box = source.closest('[data-clear-on-success]');
        if (box && event.detail.successful) { box.replaceChildren(); }
    });
})();
